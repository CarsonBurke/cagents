#[cfg(any(not(feature = "ui"), test))]
use std::time::Instant;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs::{File, OpenOptions},
    io,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    str::FromStr,
    sync::{Mutex, MutexGuard},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use thiserror::Error;

use crate::{
    model::{
        BootId, BrowserRestoreFidelity, BrowserSession, CardId, CardKind, CardState, Cards,
        ChannelId, Existence, HostSessionProof, OperationId, ProjectChannel, ProjectId,
        ProjectState, TerminalContinuity, TerminalId, TerminalSession, Tombstone,
        TranscriptMetadata, WorkspaceDestination, WorkspaceId, WorkspaceState, WorktreeId,
        WorktreeState, normalize_project_channels,
    },
    secure_file::{
        migrate_existing_private_file, prepare_private_directory, validate_and_privatize_open_file,
    },
    terminal::{DEFAULT_TRANSCRIPT_MAX_BYTES, TRANSCRIPT_TRUNCATED_MARKER},
};

#[cfg(any(feature = "ui", test))]
mod chat_terminal_handoff;
mod refusal;
#[cfg(feature = "ui")]
mod review_cache;
#[cfg(feature = "ui")]
mod update_resume;

#[cfg(test)]
mod history_scale;
pub(crate) use refusal::invalid_state;
pub use refusal::{CARD_RESURRECTION, RefusedCheck, Violation};
#[cfg(feature = "ui")]
pub use update_resume::{Taken, UpdateResumeStore};

// Format 12 introduces retained Claude descriptors that older readers cannot
// decode safely. Admission must reject them before partial workspace loading
// can omit a card and a later snapshot can tombstone it. This supplements the
// normal local IPC startup gate; it also fences permitted old-set/remote opens.
pub const CURRENT_SCHEMA_VERSION: u32 = 14;
pub const DEFAULT_BUSY_TIMEOUT: Duration = Duration::from_secs(5);
pub const MAX_BUSY_TIMEOUT: Duration = Duration::from_secs(10);
const PRIVATE_FILE_MODE: u32 = 0o600;

/// Metadata field names for a workspace's channel rows and its selected
/// channel.
///
/// They still spell the concept `thread`, the name the project-level container
/// carried before it was renamed to a channel. A key-value row has no serde
/// alias to fall back on, so writing a new spelling would orphan the
/// navigation state of every workspace an earlier build saved, and reading
/// both spellings forever costs a permanent second lookup for no user-visible
/// gain. The durable key is therefore deliberately independent of the Rust
/// vocabulary.
const CHANNELS_FIELD: &str = "threads";
const ACTIVE_CHANNEL_FIELD: &str = "active_thread";

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("SQLite state store error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("state serialization error: {0}")]
    Serialization(#[from] serde_json::Error),
    #[error("state storage I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("invalid {kind} UUID `{value}`: {source}")]
    InvalidUuid {
        kind: &'static str,
        value: String,
        source: uuid::Error,
    },
    #[error("state store schema {found} is newer than supported schema {supported}")]
    UnsupportedSchema { found: u32, supported: u32 },
    #[error("stale generation for {entity}: expected {expected}, actual {actual}")]
    StaleGeneration {
        entity: String,
        expected: u64,
        actual: u64,
    },
    /// A write that breaks one of storage's rules; see [`invalid_state!`].
    #[error("invalid state: {0}")]
    InvalidState(Violation),
    /// Data decoded from storage, rather than content supplied by a writer.
    #[error("corrupt stored {field}: {reason}")]
    CorruptRow { field: String, reason: String },
    /// Storage failed on `card` within a larger write, such as a workspace
    /// snapshot, so the caller can say which card the failure concerns.
    #[error("card {card}: {error}")]
    Card {
        card: CardId,
        error: Box<StoreError>,
    },
    #[error("busy timeout must be greater than zero and no more than {maximum:?}")]
    InvalidBusyTimeout { maximum: Duration },
    #[error("state store mutex was poisoned")]
    MutexPoisoned,
    #[error("state store has already been shut down")]
    Closed,
}

impl StoreError {
    fn corrupt_row(field: impl Into<String>, reason: impl std::fmt::Display) -> Self {
        Self::CorruptRow {
            field: field.into(),
            reason: reason.to_string(),
        }
    }

    /// Whether storage refuses a write because of what the write contains, so
    /// offering the same content again can only fail the same way; see
    /// [`StoreError::refused_check`].
    ///
    /// A foreign-key violation is a refusal too. The only parent a caller can
    /// send a write ahead of is a worktree's project, and the session writer
    /// holds a worktree back until its project has a row; project rows are
    /// never deleted, since closing one stores a tombstone. A missing parent
    /// anywhere else is a fault in the write itself.
    pub fn refuses_content(&self) -> bool {
        self.refused_check().is_some()
    }

    /// Attributes this error to `card`. A stale generation stays as it is:
    /// it concerns the whole snapshot's base, which the caller rebases.
    fn in_card(self, card: CardId) -> Self {
        match self {
            Self::StaleGeneration { .. } | Self::Card { .. } => self,
            error => Self::Card {
                card,
                error: Box::new(error),
            },
        }
    }
}

pub type Result<T> = std::result::Result<T, StoreError>;

#[derive(Debug, Clone)]
pub struct StoreOptions {
    pub busy_timeout: Duration,
}

impl Default for StoreOptions {
    fn default() -> Self {
        Self {
            busy_timeout: DEFAULT_BUSY_TIMEOUT,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryReport {
    pub dirty_shutdown: bool,
    pub boot_changed: bool,
    pub operations_requiring_reconciliation: usize,
    pub terminals_downgraded: usize,
    /// Terminal records recovery could not decode and left unchanged.
    pub terminals_unreadable: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PersistedCardKind {
    Terminal,
    Chat,
    Browser,
    PullRequests,
    Repository,
    Settings,
    Accounts,
    Automations,
    Work,
}

impl PersistedCardKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Terminal => "terminal",
            Self::Chat => "chat",
            Self::Browser => "browser",
            Self::PullRequests => "pull_requests",
            Self::Repository => "repository",
            Self::Settings => "settings",
            Self::Accounts => "accounts",
            Self::Automations => "automations",
            Self::Work => "work",
        }
    }

    fn parse(value: &str) -> Result<Self> {
        match value {
            "terminal" => Ok(Self::Terminal),
            "chat" => Ok(Self::Chat),
            "browser" => Ok(Self::Browser),
            "pull_requests" => Ok(Self::PullRequests),
            "repository" => Ok(Self::Repository),
            "settings" => Ok(Self::Settings),
            "accounts" => Ok(Self::Accounts),
            "automations" => Ok(Self::Automations),
            "work" => Ok(Self::Work),
            other => Err(StoreError::corrupt_row(
                "card kind",
                format!("unknown kind `{other}`"),
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CardSummary {
    pub id: CardId,
    pub generation: u64,
    pub ordinal: usize,
    pub title: String,
    pub width_fraction: f32,
    pub existence: Existence,
    pub kind: PersistedCardKind,
}

/// A retained native conversation, including cards closed in an earlier run.
#[derive(Debug, Clone)]
pub struct SavedConversation {
    pub card: CardId,
    pub title: String,
    pub session: crate::chat::Session,
    pub open: bool,
    pub updated_at_unix_ms: i64,
}

/// An open card [`StateStore::load_workspace_restored`] left out of the
/// workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreWarning {
    pub card: CardId,
    pub title: String,
    pub problem: RestoreProblem,
}

/// Why an open card could not be restored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestoreProblem {
    /// The workspace lists the card, but storage holds no record of it.
    Missing,
    /// Storage holds the card's record, unchanged, but could not decode it, for
    /// the reason given.
    Unreadable(String),
}

/// A restored workspace together with the cards that could not be restored
/// into it.
///
/// The warnings exist so a failed card is a reportable event rather than a
/// silent deletion: the shell shows them, and the writer lane keeps running.
#[derive(Debug, Clone, PartialEq)]
pub struct RestoredWorkspace {
    pub state: WorkspaceState,
    /// One per open card that was left out, in workspace order.
    pub warnings: Vec<RestoreWarning>,
    /// The stored generations of omitted unreadable open cards and legacy
    /// chat snapshot absences. A writer that receives one of these panes from
    /// a shared view can offer it again against the generation it restored.
    pub unrestored: BTreeMap<CardId, u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WorkspaceManifest {
    pub id: WorkspaceId,
    pub generation: u64,
    pub schema_version: u32,
    pub existence: Existence,
    pub focused: Option<CardId>,
    pub active_worktree: Option<PathBuf>,
    pub worktree_focus: HashMap<PathBuf, CardId>,
    pub project_order: Vec<ProjectId>,
    pub channels: Vec<ProjectChannel>,
    pub active_channel: Option<ChannelId>,
    pub card_scopes: HashMap<CardId, PathBuf>,
    pub chat_drafts: HashMap<CardId, String>,
    pub chat_draft_attachments: HashMap<CardId, Vec<crate::chat::Attachment>>,
    pub chat_draft_deliveries: HashMap<CardId, crate::model::ChatDraftDelivery>,
    pub chat_draft_models: HashMap<CardId, crate::model::ChatDraftModel>,
    pub chat_waiting_messages: HashMap<CardId, crate::model::SavedQueue>,
    pub chat_update_held: HashMap<CardId, Vec<crate::model::UpdateHeldPrompt>>,
    pub kept_chat_drafts: HashMap<CardId, crate::model::KeptChatDraft>,
    pub stopping_chats: Vec<crate::model::StoppingChat>,
    pub pending_chat_close_acknowledgements: BTreeSet<uuid::Uuid>,
    pub pending_chat_pane_removals: HashMap<CardId, crate::chat::Session>,
    pub pending_pane_closes: HashMap<CardId, crate::workspace_model::views::PendingPaneClose>,
    pub agent_updates: BTreeMap<CardId, Option<(ProjectId, WorktreeId)>>,
    pub workspace_history: Vec<WorkspaceDestination>,
    pub repository_navigation: HashMap<CardId, crate::model::RepositoryNavigation>,
    pub workspace_model_identity: Option<uuid::Uuid>,
    pub local_only_cards: HashSet<CardId>,
    pub pending_chat_admissions: HashMap<CardId, crate::chat::Session>,
    pub pending_terminal_creations: HashSet<CardId>,
    pub cards: Vec<CardSummary>,
    pub updated_at_unix_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceSummary {
    pub id: WorkspaceId,
    pub generation: u64,
    pub existence: Existence,
    pub open_card_count: usize,
    pub focused: Option<CardId>,
    pub updated_at_unix_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingOperationStatus {
    Pending,
    NeedsReconciliation,
    Applied,
    RolledBack,
}

impl PendingOperationStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::NeedsReconciliation => "needs_reconciliation",
            Self::Applied => "applied",
            Self::RolledBack => "rolled_back",
        }
    }

    fn parse(value: &str) -> Result<Self> {
        match value {
            "pending" => Ok(Self::Pending),
            "needs_reconciliation" => Ok(Self::NeedsReconciliation),
            "applied" => Ok(Self::Applied),
            "rolled_back" => Ok(Self::RolledBack),
            other => Err(StoreError::corrupt_row(
                "pending-operation status",
                format!("unknown status `{other}`"),
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PendingOperation {
    pub id: OperationId,
    pub entity_kind: String,
    pub entity_id: String,
    pub action: String,
    pub base_generation: u64,
    pub payload: Value,
    pub status: PendingOperationStatus,
    pub created_at_unix_ms: i64,
    pub updated_at_unix_ms: i64,
}

/// A fresh local view of saved bytes. This grants no provider, retirement,
/// descriptor replacement, or canonical-pane ownership authority.
#[derive(Debug, Clone, PartialEq, Serialize, serde::Deserialize)]
pub struct RetainedChatCopy {
    pub workspace: WorkspaceId,
    pub source_card: CardId,
    pub source: crate::chat::Session,
    pub copy: CardState,
    pub draft: String,
    /// The draft's exact attachments, committed with this inert copy: managed
    /// images with their receipts, and the files it names by path.
    /// Empty omission preserves the digest of pre-image retained-copy receipts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<crate::chat::Attachment>,
    /// The unstarted draft's model and effort, committed with its content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft_model: Option<crate::model::ChatDraftModel>,
    pub scope: Option<PathBuf>,
    pub channel: Option<crate::model::ChannelId>,
}

impl RetainedChatCopy {
    fn validate(&self) -> Result<()> {
        if self.copy.id == self.source_card
            || !self.copy.existence.is_open()
            || !self.copy.width_fraction.is_finite()
            || self.copy.width_fraction <= 0.0
            || !matches!(&self.copy.kind, CardKind::Chat(session) if session == &self.source)
            || !self.source.has_valid_native_continuity()
            || (self.source.owned_codex_listener.is_some() && !self.source.owns_codex_listener())
            || self
                .draft_model
                .as_ref()
                .is_some_and(|model| !model.applies_to(&self.source))
        {
            return Err(invalid_state!(
                "Retained chat copy changed its captured source"
            ));
        }
        let mut identities = std::collections::HashSet::new();
        // A file the person chose has no identity beyond its path.
        for reference in self
            .attachments
            .iter()
            .filter_map(|attachment| attachment.reference.as_ref())
        {
            reference.validate().map_err(|message| {
                StoreError::InvalidState(Violation::new(
                    "Retained image copy has an invalid image reference",
                    message,
                ))
            })?;
            if !identities.insert((reference.device, reference.id)) {
                return Err(invalid_state!(
                    "Retained image copy repeats an image identity"
                ));
            }
        }
        Ok(())
    }

    fn project_draft_model(&self, models: &mut HashMap<CardId, crate::model::ChatDraftModel>) {
        if let Some(model) = &self.draft_model {
            models.insert(self.copy.id, model.clone());
        }
    }

    /// Keep a committed copy reachable in snapshots captured before its receipt.
    /// Only an explicit tombstone can remove it; omission cannot spend it.
    pub fn project(&self, state: &mut WorkspaceState) -> Result<()> {
        self.validate()?;
        if state.id != self.workspace {
            return Err(invalid_state!(
                "Retained chat copy belongs to another workspace"
            ));
        }
        if let Some(card) = state.cards.iter().find(|card| card.id == self.copy.id) {
            if !card.existence.is_open() {
                return Ok(());
            }
            if card.kind != self.copy.kind {
                return Err(invalid_state!(
                    "Retained chat copy source changed before saving"
                ));
            }
        } else {
            state.cards.push(self.copy.clone());
        }
        if state
            .chat_drafts
            .get(&self.copy.id)
            .is_some_and(|draft| draft != &self.draft)
        {
            return Err(invalid_state!(
                "Retained chat copy text changed before saving"
            ));
        }
        if state
            .chat_draft_attachments
            .get(&self.copy.id)
            .is_some_and(|attachments| attachments != &self.attachments)
        {
            return Err(invalid_state!(
                "Retained chat copy attachments changed before saving"
            ));
        }
        if state
            .chat_draft_models
            .get(&self.copy.id)
            .is_some_and(|model| Some(model) != self.draft_model.as_ref())
        {
            return Err(invalid_state!(
                "Retained chat copy model changed before saving"
            ));
        }
        self.project_draft_model(&mut state.chat_draft_models);
        state.chat_drafts.insert(self.copy.id, self.draft.clone());
        if !self.attachments.is_empty() {
            state
                .chat_draft_attachments
                .insert(self.copy.id, self.attachments.clone());
        }
        state.local_only_cards.insert(self.copy.id);
        state
            .pending_chat_admissions
            .insert(self.copy.id, self.source.clone());
        let channel = self
            .channel
            .and_then(|id| state.channels.iter_mut().find(|channel| channel.id == id));
        if let Some(channel) = channel {
            if !channel.cards.contains(&self.copy.id) {
                let index = channel
                    .cards
                    .iter()
                    .position(|card| *card == self.source_card)
                    .map_or(channel.cards.len(), |index| index + 1);
                channel.cards.insert(index, self.copy.id);
            }
        } else {
            // Do not recreate a channel another client deleted. The source's
            // directory still provides a local navigation home for its text.
            state.card_scopes.insert(
                self.copy.id,
                self.scope
                    .clone()
                    .unwrap_or_else(|| self.source.launch.recipe.working_directory.clone()),
            );
        }
        if let Some(scope) = &self.scope {
            state.card_scopes.insert(self.copy.id, scope.clone());
        }
        Ok(())
    }
}

/// The storage generations a snapshot is written against.
///
/// The persistence lane owns these, not the UI. A snapshot travels to the
/// writer thread as a shared `Arc<WorkspaceState>` that nobody may mutate, so
/// the base generations ride alongside it instead of being stamped into the
/// snapshot's `generation` fields. [`WorkspaceState::generation`] and
/// [`CardState::generation`] are consequently ignored by the save path; they
/// are populated by the load path for the benefit of callers that want them.
#[derive(Debug, Clone, Copy)]
pub struct SnapshotBase<'a> {
    /// The workspace generation the snapshot was derived from.
    pub workspace: u64,
    /// Per-card generations from the previous commit. A card missing from the
    /// map is new, and must therefore be absent from storage.
    pub cards: &'a BTreeMap<CardId, u64>,
}

/// An explicit adoption of a daemon's canonical pane identity. The actor and
/// its transcript keep their identity; only the local historical alias retires.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalPaneAdoption {
    pub alias: CardId,
    pub canonical: CardId,
    pub terminal: TerminalId,
}

/// A daemon-authorized canonical terminal whose archived owner is resolved by
/// the persistence writer. The UI never needs to read storage to enqueue it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalPaneRestoration {
    pub canonical: CardId,
    pub terminal: TerminalId,
}

fn select_closed_terminal_adoption(
    connection: &Connection,
    state: &WorkspaceState,
    canonical: CardId,
    terminal: TerminalId,
) -> Result<Option<TerminalPaneAdoption>> {
    let owner: Option<(String, String, String)> = connection
        .query_row(
            "SELECT c.card_id,c.workspace_id,c.existence_json FROM terminal_recipes t
             JOIN cards c ON c.card_id=t.card_id WHERE t.terminal_id=?1",
            [terminal.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((owner, workspace, existence)) = owner else {
        return Ok(None);
    };
    let alias = parse_id("terminal owner", &owner)?;
    if alias == canonical
        || workspace != state.id.to_string()
        || !matches!(
            from_json::<Existence>("terminal owner existence", &existence)?,
            Existence::Closed { .. }
        )
    {
        return Ok(None);
    }
    let Some(source) = state.cards.iter().find(|card| card.id == alias) else {
        return Ok(None);
    };
    if source.existence != from_json::<Existence>("terminal owner existence", &existence)?
        || !matches!(&source.kind, CardKind::Terminal(session) if session.id == terminal)
    {
        return Ok(None);
    }
    Ok(Some(TerminalPaneAdoption {
        alias,
        canonical,
        terminal,
    }))
}

fn validate_terminal_ownership_recovery(
    transaction: &Transaction<'_>,
    state: &WorkspaceState,
    base: SnapshotBase<'_>,
    recovery: TerminalPaneAdoption,
) -> Result<()> {
    let invalid = |check: &'static str| StoreError::InvalidState(Violation::new(check, check));
    if base.cards.contains_key(&recovery.canonical)
        || transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM cards WHERE card_id=?1)",
            [recovery.canonical.to_string()],
            |row| row.get::<_, bool>(0),
        )?
    {
        return Err(invalid(
            "terminal ownership recovery refused: the live pane has already been saved",
        ));
    }
    if select_closed_terminal_adoption(transaction, state, recovery.canonical, recovery.terminal)?
        != Some(recovery)
    {
        return Err(invalid(
            "terminal ownership recovery refused: the exact closed owner changed",
        ));
    }
    let source = state.cards.iter().find(|card| card.id == recovery.alias);
    let target = state
        .cards
        .iter()
        .find(|card| card.id == recovery.canonical);
    let (Some(source), Some(target)) = (source, target) else {
        return Err(invalid(
            "terminal ownership recovery refused: both panes must remain in the window",
        ));
    };
    let (CardKind::Terminal(archived), CardKind::Terminal(live)) = (&source.kind, &target.kind)
    else {
        return Err(invalid(
            "terminal ownership recovery refused: both panes must retain their terminal descriptors",
        ));
    };
    if !target.existence.is_open()
        || live.id != recovery.terminal
        || archived != live
        || load_terminal_record(transaction, recovery.alias)? != *archived
    {
        return Err(invalid(
            "the terminal recipe or continuity evidence changed",
        ));
    }
    Ok(())
}

/// What storage holds after a workspace snapshot commits. The writer lane keeps
/// this as the base for its next snapshot.
#[derive(Debug, Default)]
pub struct WorkspaceCommit {
    pub generation: u64,
    /// Every card row the workspace owns after the commit, tombstones included,
    /// so a later snapshot that still carries a closed card has a valid base.
    pub card_generations: BTreeMap<CardId, u64>,
    /// Open cards whose content storage refused while the rest of the snapshot
    /// committed, each as a [`StoreError::Card`]. Storage keeps what it held
    /// for each of them, so they stay unsaved until a later snapshot lands
    /// their content or closes them.
    pub refused: Vec<StoreError>,
}

/// The generations storage holds right now for a workspace and every card row
/// it owns.
///
/// This is [`WorkspaceCommit`] read back rather than returned by a commit, and
/// it exists for one caller: a writer whose base storage rejected as stale
/// needs the live generations to retry its own unchanged content against.
/// Tombstoned cards are included because the save path checks a snapshot
/// against every card row the workspace owns, not only the open ones.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StoredGenerations {
    pub workspace: u64,
    pub cards: BTreeMap<CardId, u64>,
}

struct StoreInner {
    connection: Connection,
    closed: bool,
    offered_cards: OfferedCards,
}

/// What this connection has learned about the cards a window offers in every
/// snapshot it saves, by card.
///
/// A window offers every card it holds in every snapshot, though a flush
/// usually follows a change to one of them. A long-lived window holds far more
/// closed cards than open ones, and a closed card rarely changes again.
/// Remembering how each card was settled is what keeps every flush from
/// serializing all of them to compare with storage once more.
///
/// None of it is persisted. A store opened afresh remembers nothing, so its
/// first snapshot offers every card on its merits, as any snapshot did before
/// this was remembered.
#[derive(Default)]
struct OfferedCards {
    /// Closed cards whose final content storage refused.
    refused: HashMap<CardId, RefusedClosure>,
    /// Cards, open or closed, whose content storage holds.
    settled: HashMap<CardId, SettledCard>,
    /// Open cards and legacy chat snapshot absences that restore could not decode.
    /// A snapshot that leaves an unreadable open card out has not closed it.
    /// Legacy absences can be candidates for an exact handoff receipt.
    unrestored: HashMap<CardId, UnrestoredCard>,
}

/// A card row storage could not decode when it restored the workspace.
///
/// Every write to a card row advances its generation, so the row is the one
/// that could not be decoded exactly while it still carries `generation`.
/// Nothing has to be forgotten when a snapshot that replaces it commits, or
/// remembered again when one rolls back.
struct UnrestoredCard {
    workspace: WorkspaceId,
    generation: u64,
}

impl UnrestoredCard {
    fn holds(&self, workspace: WorkspaceId, stored: &ExistingCard) -> bool {
        self.workspace == workspace && self.generation == stored.generation
    }
}

/// A closed card's final content as storage refused it, with the generation
/// storage held for the card once the refusal was settled.
///
/// A refusal is a property of the content offered and the row it was offered
/// over ([`StoreError::refuses_content`]), and a window keeps offering the
/// cards it closed in every snapshot it saves. Remembering the refusal is what
/// keeps that from becoming the same failed write, and the same warning, on
/// every save for as long as the window stays open.
///
/// It is deliberately not persisted: the next run offers the content once
/// more, which is also how a build whose rules changed gets to accept it.
struct RefusedClosure {
    workspace: WorkspaceId,
    offered: CardState,
    generation: u64,
}

impl RefusedClosure {
    /// Whether offering `card` over `stored` in `workspace` is the offer
    /// already refused, with nothing left for it to store.
    fn repeats(
        &self,
        workspace: WorkspaceId,
        card: &CardState,
        stored: Option<&ExistingCard>,
    ) -> bool {
        // Destructured in full so that a field added to `CardState` has to be
        // classified here: what a card write stores is compared, and what
        // only describes the running window is not.
        let CardState {
            id: _,
            generation: _,
            title,
            width_fraction,
            existence,
            kind,
        } = &self.offered;
        // An open row still has the tombstone to take, so only a row that is
        // absent or already closed makes the offer a pure repeat.
        stored.is_none_or(|stored| !stored.existence.is_open())
            && self.workspace == workspace
            && self.generation == stored.map_or(0, |stored| stored.generation)
            && *title == card.title
            && *width_fraction == card.width_fraction
            && *existence == card.existence
            && *kind == card.kind
    }
}

/// A card's content as a write by this connection left it, with the
/// fingerprint that write stored.
///
/// Skipping a card whose fingerprint storage already holds is what
/// [`save_card`] does for every card; computing that fingerprint is most of
/// what such a card costs, because it serializes the whole card. This keeps the
/// fingerprint with the card it was computed from, so an offer equal to that
/// card can be checked against storage without computing it again.
///
/// Nothing here is trusted without storage: the row's own fingerprint has to
/// match. Every path that changes a card row or its payload outside
/// [`save_card`] clears that fingerprint (see [`INVALIDATE_CARD_HASH`]), and
/// [`save_card`] writes a new one, so a row that still carries this one still
/// holds exactly this content, whatever was committed or rolled back since.
struct SettledCard {
    workspace: WorkspaceId,
    ordinal: usize,
    card: CardState,
    content_hash: i64,
}

impl SettledCard {
    /// Whether offering `card` at `ordinal` over `stored`, against the base
    /// generation `expected`, would leave storage as it is.
    ///
    /// That is the case when [`save_card`] would find the fingerprint it
    /// computes for the offer already stored, and its checks before that would
    /// pass. The fingerprint covers the workspace, the card's position and
    /// every value [`CardWrite`] binds, so each input to it is compared here,
    /// and a stale base is left for [`save_card`] to report.
    ///
    /// `kind` is compared by value, which equates a few spellings that
    /// serialize differently, such as a path with a redundant separator or a
    /// negative zero scroll offset. Such an offer keeps the equivalent bytes
    /// already stored, as [`RefusedClosure::repeats`] does for a refusal.
    fn holds(
        &self,
        workspace: WorkspaceId,
        ordinal: usize,
        card: &CardState,
        expected: u64,
        stored: &ExistingCard,
    ) -> bool {
        // Destructured in full so that a field added to `CardState` has to be
        // classified here: what a card write stores is compared, and what
        // only describes the running window is not.
        let CardState {
            id: _,
            generation: _,
            title,
            width_fraction,
            existence,
            kind,
        } = &self.card;
        // A write leaves an open card's row open and a closed card's closed.
        !stored.unreadable
            && stored.existence.is_open() == existence.is_open()
            && stored.generation == expected
            && stored.content_hash == Some(self.content_hash)
            && self.workspace == workspace
            && self.ordinal == ordinal
            && *title == card.title
            // By bits, as the fingerprint reads it: `-0.0 == 0.0`.
            && width_fraction.to_bits() == card.width_fraction.to_bits()
            && *existence == card.existence
            && *kind == card.kind
    }
}

/// A single serialized SQLite state store. All connection access passes through
/// one mutex, so callers cannot accidentally create a second writer lane.
pub struct StateStore {
    inner: Mutex<StoreInner>,
    /// Retained so the store can size its own WAL sidecar without asking a
    /// caller for the path it was opened with.
    path: PathBuf,
    boot_id: BootId,
    recovery: RecoveryReport,
}

impl StateStore {
    /// Publishes a named-window snapshot without racing release of a close
    /// receipt that the new window may inherit from its source.
    pub fn copy_window_snapshot(source: &Path, destination: &Path) -> Result<()> {
        let _copy = lock_window_snapshots(libc::LOCK_SH)?;
        Self::copy_snapshot(source, destination)
    }

    /// Copies a live store through SQLite's transactionally consistent VACUUM
    /// snapshot. The source is never startup-reconciled or checkpointed here.
    pub fn copy_snapshot(source: &Path, destination: &Path) -> Result<()> {
        enforce_private_database(source)?;
        let parent = destination
            .parent()
            .ok_or_else(|| invalid_state!("window database has no parent"))?;
        prepare_private_directory(parent)?;
        let temporary = tempfile::Builder::new()
            .prefix(".window-")
            .tempfile_in(parent)?;
        // VACUUM INTO accepts an existing empty file; tempfile keeps it private.
        let connection = Connection::open_with_flags(
            crate::secure_file::sqlite_path(source),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        connection.busy_timeout(DEFAULT_BUSY_TIMEOUT)?;
        connection.execute(
            "VACUUM INTO ?1",
            [crate::secure_file::sqlite_path(temporary.path())
                .to_string_lossy()
                .as_ref()],
        )?;
        temporary.as_file().sync_all()?;
        temporary
            .persist_noclobber(destination)
            .map_err(|error| StoreError::Io(error.error))?;
        File::open(parent)?.sync_all()?;
        Ok(())
    }

    pub fn load_window_view(&self) -> Result<Option<String>> {
        let inner = self.lock_inner()?;
        ensure_open(&inner)?;
        metadata(&inner.connection, "window_view_v1")
    }

    pub fn load_dismissed_update(&self) -> Result<Option<String>> {
        let inner = self.lock_inner()?;
        ensure_open(&inner)?;
        metadata(&inner.connection, "dismissed_update_v1")
    }

    pub fn save_dismissed_update(&self, identity: &str) -> Result<()> {
        if identity.is_empty() || identity.len() > 4096 {
            return Err(invalid_state!("invalid update notice identity"));
        }
        let mut inner = self.lock_inner()?;
        ensure_open(&inner)?;
        let transaction = inner
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        set_metadata(&transaction, "dismissed_update_v1", identity)?;
        transaction.commit()?;
        Ok(())
    }

    pub fn save_window_view(&self, value: &str) -> Result<()> {
        let mut inner = self.lock_inner()?;
        ensure_open(&inner)?;
        let transaction = inner
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        set_metadata(&transaction, "window_view_v1", value)?;
        transaction.commit()?;
        Ok(())
    }
    pub fn open(path: impl AsRef<Path>, boot_id: BootId) -> Result<Self> {
        Self::open_with_options(path, boot_id, StoreOptions::default())
    }

    pub fn open_with_options(
        path: impl AsRef<Path>,
        boot_id: BootId,
        options: StoreOptions,
    ) -> Result<Self> {
        if boot_id.as_str().is_empty() {
            return Err(invalid_state!("current boot ID must not be empty"));
        }
        if options.busy_timeout.is_zero() || options.busy_timeout > MAX_BUSY_TIMEOUT {
            return Err(StoreError::InvalidBusyTimeout {
                maximum: MAX_BUSY_TIMEOUT,
            });
        }

        let path = path.as_ref();
        prepare_private_database(path)?;
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW;
        let mut connection =
            Connection::open_with_flags(crate::secure_file::sqlite_path(path), flags)?;
        configure_connection(&connection, options.busy_timeout)?;
        enforce_sqlite_sidecars(path)?;
        migrate(&mut connection)?;
        let recovery = reconcile_startup(&mut connection, &boot_id)?;
        enforce_private_database(path)?;
        enforce_sqlite_sidecars(path)?;

        Ok(Self {
            inner: Mutex::new(StoreInner {
                offered_cards: OfferedCards::default(),
                connection,
                closed: false,
            }),
            path: path.to_path_buf(),
            boot_id,
            recovery,
        })
    }

    pub fn recovery_report(&self) -> &RecoveryReport {
        &self.recovery
    }

    pub fn current_boot_id(&self) -> &BootId {
        &self.boot_id
    }

    pub fn schema_version(&self) -> Result<u32> {
        let inner = self.lock_inner()?;
        ensure_open(&inner)?;
        Ok(inner
            .connection
            .pragma_query_value(None, "user_version", |row| row.get(0))?)
    }

    /// Commits a workspace snapshot.
    ///
    /// `base` supplies the generations the snapshot was derived from; the
    /// `generation` fields inside `state` are ignored. Cards whose persisted
    /// content fingerprint is unchanged are left untouched. The workspace
    /// generation advances only when the snapshot changes saved state.
    pub fn save_workspace(
        &self,
        state: &WorkspaceState,
        base: SnapshotBase<'_>,
    ) -> Result<WorkspaceCommit> {
        self.save_workspace_with_verified_handoffs(state, base, &HashMap::new())
    }

    fn save_workspace_with_verified_handoffs(
        &self,
        state: &WorkspaceState,
        base: SnapshotBase<'_>,
        handoffs: &HashMap<CardId, TerminalId>,
    ) -> Result<WorkspaceCommit> {
        let mut inner = self.lock_inner()?;
        ensure_open(&inner)?;
        let StoreInner {
            connection,
            offered_cards,
            ..
        } = &mut *inner;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let commit = save_workspace_transaction(
            &transaction,
            state,
            base,
            offered_cards,
            true,
            false,
            handoffs,
        )?;
        // A conversion defers its foreign keys, so a violation it caused would
        // surface here, attributed to no card. It cannot arise in practice:
        // the terminal and its transcript metadata move together.
        transaction.commit()?;
        Ok(commit)
    }

    /// Resolve an archived resource owner for a daemon-authorized canonical pane.
    /// Historical descriptors can share an identity, so only the recipe's actual
    /// owner can authorize this transfer. The commit rechecks ownership and CAS.
    pub fn closed_terminal_pane_adoption(
        &self,
        state: &WorkspaceState,
        canonical: CardId,
        terminal: TerminalId,
    ) -> Result<Option<TerminalPaneAdoption>> {
        let inner = self.lock_inner()?;
        ensure_open(&inner)?;
        select_closed_terminal_adoption(&inner.connection, state, canonical, terminal)
    }

    /// Repair one already-closed historical owner from an authoritative shared
    /// pane descriptor. This is maintenance of a live database: it deliberately
    /// does not run startup reconciliation or save a reconstructed workspace.
    /// Navigation, drafts, pending operations and unrelated actor proofs remain
    /// untouched. The caller must verify the supplied pane against the daemon's
    /// current shared view; this API does not authorize an actor start or resume.
    pub fn repair_closed_terminal_pane_owner(
        path: impl AsRef<Path>,
        boot_id: &BootId,
        workspace: WorkspaceId,
        canonical: &CardState,
        base: SnapshotBase<'_>,
    ) -> Result<Option<WorkspaceCommit>> {
        Self::repair_closed_terminal_pane_owner_checked(
            path, boot_id, workspace, canonical, base, None,
        )
    }

    /// Explicit maintenance of a reviewed offline pane whose authoritative
    /// configuration changed after its historical alias was closed. The caller
    /// must verify the exact shared view and absence from both daemon actor
    /// inventories before using this exception. The original launch must match
    /// storage, and neither this transfer nor its caller may start an actor.
    pub fn repair_closed_terminal_pane_owner_with_offline_recipe(
        path: impl AsRef<Path>,
        boot_id: &BootId,
        workspace: WorkspaceId,
        canonical: &CardState,
        base: SnapshotBase<'_>,
        expected_historical_launch: &crate::model::LaunchRecipe,
    ) -> Result<Option<WorkspaceCommit>> {
        Self::repair_closed_terminal_pane_owner_checked(
            path,
            boot_id,
            workspace,
            canonical,
            base,
            Some(expected_historical_launch),
        )
    }

    fn repair_closed_terminal_pane_owner_checked(
        path: impl AsRef<Path>,
        boot_id: &BootId,
        workspace: WorkspaceId,
        canonical: &CardState,
        base: SnapshotBase<'_>,
        expected_historical_launch: Option<&crate::model::LaunchRecipe>,
    ) -> Result<Option<WorkspaceCommit>> {
        let CardKind::Terminal(session) = &canonical.kind else {
            return Err(invalid_state!("canonical pane must be a terminal"));
        };
        if !canonical.existence.is_open()
            || !canonical.width_fraction.is_finite()
            || canonical.width_fraction <= 0.0
            || boot_id.as_str().is_empty()
        {
            return Err(invalid_state!("invalid canonical pane repair"));
        }
        let mut connection = Connection::open_with_flags(
            crate::secure_file::sqlite_path(path.as_ref()),
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        connection.busy_timeout(DEFAULT_BUSY_TIMEOUT)?;
        connection.pragma_update(None, "foreign_keys", "ON")?;
        let version: u32 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version != CURRENT_SCHEMA_VERSION {
            return Err(invalid_state!("repair requires the current store schema"));
        }
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if metadata(&transaction, "last_boot_id")?.as_deref() != Some(boot_id.as_str()) {
            return Err(invalid_state!("repair requires the store's current boot"));
        }
        let workspace_id = workspace.to_string();
        let actual = select_generation(&transaction, SELECT_WORKSPACE_GENERATION, &workspace_id)?;
        check_generation("workspace", workspace, base.workspace, actual)?;
        if !select_existence(&transaction, SELECT_WORKSPACE_EXISTENCE, &workspace_id)?
            .is_some_and(|existence| existence.is_open())
        {
            return Err(invalid_state!("repair requires an open workspace"));
        }
        let owner: Option<(String, String)> = transaction
            .query_row(
                "SELECT c.card_id,c.workspace_id FROM terminal_recipes t
             JOIN cards c ON c.card_id=t.card_id WHERE t.terminal_id=?1",
                [session.id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((owner, owner_workspace)) = owner else {
            return Err(invalid_state!("terminal has no historical owner"));
        };
        if owner_workspace != workspace_id {
            return Err(invalid_state!("terminal belongs to another workspace"));
        }
        let alias: CardId = parse_id("terminal owner", &owner)?;
        let stored = existing_cards(&transaction, &workspace_id)?;
        if alias == canonical.id {
            // Replays do not overwrite a canonical actor's newer runtime proof.
            return Ok(None);
        }
        let source = &stored[&alias];
        if source.existence != StoredExistence::Closed || source.kind != PersistedCardKind::Terminal
        {
            return Err(invalid_state!(
                "repair requires an already-closed terminal owner"
            ));
        }
        check_generation(
            "card",
            alias,
            base.cards.get(&alias).copied().unwrap_or(0),
            Some(source.generation),
        )?;
        if let Some(target) = stored.get(&canonical.id) {
            if !target.existence.is_open() || target.kind != PersistedCardKind::Terminal {
                return Err(invalid_state!(
                    "repair cannot replace or resurrect a canonical pane"
                ));
            }
            let target_session = load_terminal_record(&transaction, canonical.id)?;
            if target_session.id != session.id {
                return Err(invalid_state!("canonical pane owns a different terminal"));
            }
        }
        let expected_target = base.cards.get(&canonical.id).copied().unwrap_or(0);
        check_generation(
            "card",
            canonical.id,
            expected_target,
            stored.get(&canonical.id).map(|card| card.generation),
        )?;
        let archived = load_terminal_record(&transaction, alias)?;
        if expected_historical_launch.is_some_and(|expected| archived.launch != *expected) {
            return Err(invalid_state!(
                "historical launch changed since offline repair review"
            ));
        }
        let reviewed_offline_recipe = expected_historical_launch.is_some_and(|expected|
            archived.launch == *expected
                && archived.launch.working_directory == session.launch.working_directory
                && matches!(&session.continuity,TerminalContinuity::RelaunchAvailable {recipe,..} if recipe==&session.launch)
        );
        if expected_historical_launch.is_some() && !reviewed_offline_recipe {
            return Err(invalid_state!(
                "reviewed recipe repair requires the same directory and offline continuity"
            ));
        }
        if (archived.launch != session.launch && !reviewed_offline_recipe)
            || archived.owned_codex_listener != session.owned_codex_listener
            || archived.recovery_origin != session.recovery_origin
            || archived.predecessor != session.predecessor
            || archived.resume_hint != session.resume_hint
            || archived.transcript_path != session.transcript_path
        {
            return Err(invalid_state!(
                "canonical pane must preserve the historical terminal's identity and transcript"
            ));
        }
        let timestamp = now_unix_ms();
        let source_generation = next_generation(source.generation, "card", alias)?;
        transaction.pragma_update(None, "defer_foreign_keys", "ON")?;
        // Preserve existence_json byte for byte: the user's closure has its own
        // timestamp and reason, independent of this later identity transfer.
        transaction.execute(
            "UPDATE cards SET content_json=?1,content_hash=NULL,generation=?2,updated_at_unix_ms=?3 WHERE card_id=?4",
            params![to_json(&archived)?,u64_to_i64(source_generation,"card generation")?,timestamp,alias.to_string()],
        )?;
        transaction.execute(
            "UPDATE terminal_recipes SET card_id=?1 WHERE terminal_id=?2 AND card_id=?3",
            params![
                canonical.id.to_string(),
                session.id.to_string(),
                alias.to_string()
            ],
        )?;
        let ordinal: i64 = transaction.query_row(
            "SELECT COALESCE((SELECT ordinal FROM cards WHERE card_id=?1),
                 (SELECT COALESCE(MAX(ordinal),-1)+1 FROM cards WHERE workspace_id=?2))",
            params![canonical.id.to_string(), workspace_id],
            |row| row.get(0),
        )?;
        let ordinal =
            usize::try_from(ordinal).map_err(|_| invalid_state!("invalid card ordinal"))?;
        let target_generation = save_card(
            &transaction,
            &workspace_id,
            ordinal,
            canonical,
            expected_target,
            stored.get(&canonical.id),
            timestamp,
        )?
        .generation;
        let generation = next_generation(base.workspace, "workspace", workspace)?;
        transaction.execute(
            "UPDATE workspaces SET generation=?1,updated_at_unix_ms=?2 WHERE workspace_id=?3",
            params![
                u64_to_i64(generation, "workspace generation")?,
                timestamp,
                workspace_id
            ],
        )?;
        let mut card_generations: BTreeMap<_, _> = stored
            .into_iter()
            .map(|(id, card)| (id, card.generation))
            .collect();
        card_generations.insert(alias, source_generation);
        card_generations.insert(canonical.id, target_generation);
        transaction.commit()?;
        Ok(Some(WorkspaceCommit {
            generation,
            card_generations,
            refused: Vec::new(),
        }))
    }

    /// Commit canonical pane adoption and the complete navigation snapshot in
    /// one transaction. Ordinary snapshots cannot transfer resource ownership.
    pub fn save_workspace_with_terminal_adoptions(
        &self,
        state: &WorkspaceState,
        base: SnapshotBase<'_>,
        adoptions: &[TerminalPaneAdoption],
    ) -> Result<WorkspaceCommit> {
        self.save_workspace_with_terminal_panes(state, base, adoptions, &[])
    }

    /// Resolve restored recipe ownership and commit all canonical changes in
    /// the same ordered writer transaction as their navigation snapshot.
    pub fn save_workspace_with_terminal_panes(
        &self,
        state: &WorkspaceState,
        base: SnapshotBase<'_>,
        adoptions: &[TerminalPaneAdoption],
        restorations: &[TerminalPaneRestoration],
    ) -> Result<WorkspaceCommit> {
        self.save_workspace_with_terminal_panes_and_recovery(
            state,
            base,
            adoptions,
            restorations,
            None,
            &HashMap::new(),
        )
    }

    /// Explicitly recover an unsaved pane from an exact closed historical owner.
    /// The complete workspace and the ownership transfer commit together; this
    /// never permits an ordinary snapshot to take another pane's identity.
    pub fn save_workspace_recovering_terminal_owner(
        &self,
        state: &WorkspaceState,
        base: SnapshotBase<'_>,
        recovery: TerminalPaneAdoption,
    ) -> Result<WorkspaceCommit> {
        self.save_workspace_with_terminal_panes_and_recovery(
            state,
            base,
            &[],
            &[],
            Some(recovery),
            &HashMap::new(),
        )
    }

    fn save_workspace_with_terminal_panes_and_recovery(
        &self,
        state: &WorkspaceState,
        base: SnapshotBase<'_>,
        adoptions: &[TerminalPaneAdoption],
        restorations: &[TerminalPaneRestoration],
        recovery: Option<TerminalPaneAdoption>,
        handoffs: &HashMap<CardId, TerminalId>,
    ) -> Result<WorkspaceCommit> {
        if adoptions.is_empty() && restorations.is_empty() && recovery.is_none() {
            return self.save_workspace_with_verified_handoffs(state, base, handoffs);
        }
        let mut inner = self.lock_inner()?;
        ensure_open(&inner)?;
        let StoreInner {
            connection,
            offered_cards,
            ..
        } = &mut *inner;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changes_before = transaction.total_changes();
        transaction.execute_batch("PRAGMA defer_foreign_keys=ON")?;
        let mut prepared = state.clone();
        let mut generations = base.cards.clone();
        let mut adoptions = adoptions.to_vec();
        if let Some(recovery) = recovery {
            validate_terminal_ownership_recovery(&transaction, state, base, recovery)?;
            adoptions.push(recovery);
        }
        for restoration in restorations {
            // A restoration only ever adds an ownership transfer. One whose
            // pane no longer holds that terminal open, as when it switched to
            // a chat since, has nothing left to restore, and refusing the
            // window for it would leave every other pane unsaved.
            if !state.cards.iter().any(|card| card.id == restoration.canonical
                && card.existence.is_open()
                && matches!(&card.kind, CardKind::Terminal(session) if session.id == restoration.terminal)) {
                tracing::warn!(
                    card = %restoration.canonical,
                    terminal = %restoration.terminal,
                    "passing over a terminal restoration its pane no longer holds"
                );
                continue;
            }
            if let Some(adoption) = select_closed_terminal_adoption(
                &transaction,
                state,
                restoration.canonical,
                restoration.terminal,
            )? && !adoptions.contains(&adoption)
            {
                adoptions.push(adoption);
            }
        }
        // The panes whose terminal ownership this commit transfers.
        let mut transferring = BTreeSet::new();
        for adoption in &adoptions {
            let source = state
                .cards
                .iter()
                .find(|card| card.id == adoption.alias)
                .ok_or_else(|| invalid_state!("pane adoption needs its closed alias"))?;
            let target = state
                .cards
                .iter()
                .find(|card| card.id == adoption.canonical)
                .ok_or_else(|| invalid_state!("pane adoption needs its canonical pane"))?;
            if adoption.alias == adoption.canonical
                || source.existence.is_open()
                || !target.existence.is_open()
                || !matches!(&source.kind, CardKind::Terminal(session) if session.id == adoption.terminal)
                || !matches!(&target.kind, CardKind::Terminal(session) if session.id == adoption.terminal)
            {
                return Err(invalid_state!(
                    "pane adoption must retain an exact terminal identity and retire its alias"
                ));
            }
            let owner: Option<String> = transaction
                .query_row(
                    "SELECT card_id FROM terminal_recipes WHERE terminal_id=?1",
                    [adoption.terminal.to_string()],
                    |row| row.get(0),
                )
                .optional()?;
            if owner.as_deref() == Some(&adoption.canonical.to_string()) {
                continue;
            }
            let row: Option<(String, u64)> = transaction
                .query_row(
                    "SELECT workspace_id,generation FROM cards WHERE card_id=?1",
                    [adoption.alias.to_string()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let Some((workspace, generation)) = row else {
                if owner.is_some() {
                    return Err(invalid_state!("terminal is owned by an unrelated pane"));
                }
                // Inventory discovery may not have been written yet. There is
                // no historical row to archive or resurrect in this case.
                prepared.cards.retain(|card| card.id != adoption.alias);
                continue;
            };
            if workspace != state.id.to_string()
                || owner.as_deref() != Some(&adoption.alias.to_string())
            {
                return Err(invalid_state!(
                    "pane adoption cannot take another pane's resource"
                ));
            }
            let expected = base.cards.get(&adoption.alias).copied().unwrap_or(0);
            if generation != expected {
                return Err(StoreError::StaleGeneration {
                    entity: format!("card {}", adoption.alias),
                    expected,
                    actual: generation,
                });
            }
            let archived = load_terminal_record(&transaction, adoption.alias)?;
            let next = next_generation(generation, "card", adoption.alias)?;
            transaction.execute("UPDATE cards SET content_json=?1, content_hash=NULL, existence_json=?2,generation=?3,updated_at_unix_ms=?4 WHERE card_id=?5", params![to_json(&archived)?,to_json(&source.existence)?,u64_to_i64(next,"card generation")?,now_unix_ms(),adoption.alias.to_string()])?;
            let moved = transaction.execute(
                "UPDATE terminal_recipes SET card_id=?1 WHERE terminal_id=?2 AND card_id=?3",
                params![
                    adoption.canonical.to_string(),
                    adoption.terminal.to_string(),
                    adoption.alias.to_string()
                ],
            )?;
            if moved != 1 {
                return Err(invalid_state!(
                    "terminal ownership changed during pane adoption"
                ));
            }
            transaction.execute(INVALIDATE_CARD_HASH, [adoption.canonical.to_string()])?;
            generations.insert(adoption.alias, next);
            transferring.extend([adoption.alias, adoption.canonical]);
        }
        // An ownership transfer commits with both of its panes or not at all.
        // Any other pane whose content storage refuses keeps what storage
        // holds for it, as in an ordinary snapshot: one refused pane must not
        // leave the rest of the window, and every pane's first message,
        // unsaved.
        let mut commit = save_workspace_transaction(
            &transaction,
            &prepared,
            SnapshotBase {
                workspace: base.workspace,
                cards: &generations,
            },
            offered_cards,
            true,
            transaction.total_changes() != changes_before,
            handoffs,
        )?;
        if let Some(index) = commit.refused.iter().position(
            |error| matches!(error, StoreError::Card { card, .. } if transferring.contains(card)),
        ) {
            // Dropping the transaction rolls the transfer back with the rest.
            return Err(commit.refused.swap_remove(index));
        }
        transaction.commit()?;
        Ok(commit)
    }

    /// Reads the generations a rejected write has to be rebased onto.
    ///
    /// [`Self::save_workspace`] rejects a snapshot whose base generations are
    /// not the ones storage holds, and the writer lane cannot derive the live
    /// ones from the rejection: the error names the workspace that moved, not
    /// every card row. This returns the whole base instead, so the lane can
    /// write the same content against it.
    ///
    /// A workspace generation and its card rows are the whole base, because
    /// they are the only compare-and-set counters a snapshot is checked
    /// against. Everything `save_workspace_transaction` keeps in `metadata` -
    /// the navigation fields, the channel list and selected channel, the card
    /// scopes, and the shared workspace model identity - has no generation of
    /// its own: those rows are written inside the same transaction and are
    /// therefore guarded by the workspace generation returned here. A rebase
    /// that reseats the workspace and its cards consequently covers them too,
    /// and nothing has to be added here when a new navigation field is
    /// persisted alongside them.
    pub fn stored_generations(&self, id: WorkspaceId) -> Result<StoredGenerations> {
        let inner = self.lock_inner()?;
        ensure_open(&inner)?;
        let workspace_id = id.to_string();
        // A workspace with no row yet is written against generation zero, the
        // same base a never-committed snapshot starts from.
        let workspace = select_generation(
            &inner.connection,
            SELECT_WORKSPACE_GENERATION,
            &workspace_id,
        )?
        .unwrap_or(0);
        let mut statement = inner
            .connection
            .prepare_cached(SELECT_WORKSPACE_CARD_GENERATIONS)?;
        let rows = statement.query_map([&workspace_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        let mut cards = BTreeMap::new();
        for row in rows {
            let (card_id, generation) = row?;
            cards.insert(
                parse_id("card", &card_id)?,
                i64_to_u64(generation, "card generation")?,
            );
        }
        Ok(StoredGenerations { workspace, cards })
    }

    /// The generation storage holds for one project, or `None` when it holds no
    /// row for it. Companion to [`Self::stored_generations`] for the catalog
    /// entities, which carry their base inside the state they write.
    pub fn stored_project_generation(&self, id: ProjectId) -> Result<Option<u64>> {
        let inner = self.lock_inner()?;
        ensure_open(&inner)?;
        select_generation(
            &inner.connection,
            SELECT_PROJECT_GENERATION,
            &id.to_string(),
        )
    }

    pub fn stored_worktree_generation(&self, id: WorktreeId) -> Result<Option<u64>> {
        let inner = self.lock_inner()?;
        ensure_open(&inner)?;
        select_generation(
            &inner.connection,
            SELECT_WORKTREE_GENERATION,
            &id.to_string(),
        )
    }

    /// Atomically replaces the terminal identity owned by an existing terminal card.
    ///
    /// This is the explicit relaunch cutover path. Normal workspace snapshots still
    /// reject payload identity changes through `ensure_payload_identity`.
    pub fn replace_terminal_identity(
        &self,
        card_id: CardId,
        expected_terminal_id: TerminalId,
        replacement: &TerminalSession,
    ) -> Result<()> {
        self.replace_terminal_identity_with_prior_output(
            card_id,
            expected_terminal_id,
            replacement,
            &[],
        )
    }

    /// Keep output from intermediate terminal identities that did not reach a snapshot.
    pub fn replace_terminal_identity_with_prior_output(
        &self,
        card_id: CardId,
        expected_terminal_id: TerminalId,
        replacement: &TerminalSession,
        previous_output: &[PriorTerminalTranscript],
    ) -> Result<()> {
        let mut inner = self.lock_inner()?;
        ensure_open(&inner)?;
        let transaction = inner
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        replace_terminal_identity_transaction(
            &transaction,
            card_id,
            expected_terminal_id,
            replacement,
            previous_output,
        )?;
        transaction.commit()?;
        Ok(())
    }

    /// Atomically puts a new conversation in an existing chat card.
    ///
    /// This is the explicit restart path - another provider or account for a
    /// thread that has not begun, or a fresh start after a failed resume.
    /// Normal workspace snapshots still reject a chat card whose conversation
    /// identity changed through `validate_chat_identity`.
    pub fn replace_chat_identity(
        &self,
        card_id: CardId,
        expected_id: TerminalId,
        replacement: &crate::chat::Session,
    ) -> Result<()> {
        let mut inner = self.lock_inner()?;
        ensure_open(&inner)?;
        let transaction = inner
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        replace_chat_identity_transaction(&transaction, card_id, expected_id, replacement)?;
        transaction.commit()?;
        Ok(())
    }

    /// Atomically puts the conversation a chat card's shared view holds in
    /// place of the one this store last saved for it.
    ///
    /// Another client changed what the card's conversation is bound to, by
    /// starting the draft it showed, giving it another one, resuming it or
    /// returning it to a draft, and that client's own store recorded the
    /// replacement. This store only follows the canonical view, so the
    /// conversation may already have begun; it is accepted on the same
    /// evidence a snapshot accepts for a card it has never held.
    ///
    /// A stopgap for windows that keep their own copy of each card, with
    /// `chat_identity_change` its only other dependency: once the daemon's
    /// store alone holds card content, nothing is left to adopt.
    pub fn adopt_chat_identity(
        &self,
        card_id: CardId,
        expected_id: TerminalId,
        canonical: &crate::chat::Session,
    ) -> Result<()> {
        let mut inner = self.lock_inner()?;
        ensure_open(&inner)?;
        let transaction = inner
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        adopt_chat_identity_transaction(&transaction, card_id, expected_id, canonical)?;
        transaction.commit()?;
        Ok(())
    }

    /// A provider-confirmed account recovery retains the external conversation
    /// and changes only its account and runtime identity. Compare the complete
    /// source descriptor so a stale recovery cannot overwrite newer ownership.
    pub fn rebind_chat_account(
        &self,
        card_id: CardId,
        source: &crate::chat::Session,
        replacement: &crate::chat::Session,
    ) -> Result<()> {
        if !crate::chat::is_account_recovery(source, replacement)
            || !replacement
                .proof
                .as_ref()
                .is_some_and(HostSessionProof::is_complete)
        {
            return Err(invalid_state!(
                "Account recovery has no exact confirmed conversation"
            ));
        }
        self.rebind_chat_descriptor(card_id, source, replacement)
    }

    /// Commit the daemon-prepared successor of a stranded retained Claude card.
    /// The daemon allocated it only after proving the old owner gone; the card
    /// keeps the same named conversation, launch and account under the new
    /// allocation that the successor's own start proved.
    pub fn rebind_chat_resume(
        &self,
        card_id: CardId,
        source: &crate::chat::Session,
        replacement: &crate::chat::Session,
    ) -> Result<()> {
        if !crate::chat::is_retained_resume_commit(source, replacement) {
            return Err(invalid_state!(
                "The resumed conversation is not the exact successor of the saved one"
            ));
        }
        self.rebind_chat_descriptor(card_id, source, replacement)
    }

    /// Commit a provider-confirmed descriptor transition from authenticated daemon
    /// upgrade lineage. Ordinary snapshots cannot authorize this transition.
    pub fn rebind_chat_upgrade(
        &self,
        card_id: CardId,
        source: &crate::chat::Session,
        replacement: &crate::chat::Session,
    ) -> Result<()> {
        // Retained actor recovery requires the immutable witness from the
        // authenticated Resolve/Attach/snapshot handshake. Descriptor values
        // alone cannot certify either an actor epoch or a learned identity.
        if matches!(
            source.native_continuity,
            crate::chat::NativeContinuity::RetainedClaudeActor { .. }
        ) || matches!(
            replacement.native_continuity,
            crate::chat::NativeContinuity::RetainedClaudeActor { .. }
        ) || !(crate::chat::is_upgrade_recovery(source, replacement)
            || crate::chat::is_upgrade_identity_learning(source, replacement))
        {
            return Err(invalid_state!(
                "Upgrade recovery changed the saved conversation configuration or lacks complete distinct ownership proofs"
            ));
        }
        self.rebind_chat_descriptor(card_id, source, replacement)
    }

    /// Consume only the immutable witness minted by the authenticated client
    /// handshake. Two descriptor values cannot authorize a retained reset.
    #[cfg(feature = "ui")]
    pub fn rebind_authenticated_chat_upgrade(
        &self,
        card_id: CardId,
        recovery: &crate::chat::client::UpgradeRecovery,
    ) -> Result<()> {
        if !recovery.validate() {
            return Err(invalid_state!(
                "Invalid authenticated chat recovery witness"
            ));
        }
        self.rebind_chat_descriptor(card_id, recovery.source(), recovery.replacement())
    }

    fn rebind_chat_descriptor(
        &self,
        card_id: CardId,
        source: &crate::chat::Session,
        replacement: &crate::chat::Session,
    ) -> Result<()> {
        let mut inner = self.lock_inner()?;
        ensure_open(&inner)?;
        let transaction = inner
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_current_descriptor_write(&transaction)?;
        let (kind, content, existence): (String, Option<String>, String) = transaction.query_row(
            "SELECT kind_tag, content_json, existence_json FROM cards WHERE card_id = ?1",
            [card_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        if kind != PersistedCardKind::Chat.as_str()
            || !from_json::<Existence>("card existence", &existence)?.is_open()
        {
            return Err(invalid_state!(
                "The recovery card is no longer an open chat"
            ));
        }
        let stored: crate::chat::Session = from_json(
            "chat card",
            &content.ok_or_else(|| StoreError::CorruptRow {
                field: "chat card".into(),
                reason: "The recovery source has no payload".into(),
            })?,
        )?;
        if &stored == replacement {
            return Ok(());
        }
        if &stored != source {
            return Err(invalid_state!(
                "The saved conversation changed before recovery committed"
            ));
        }
        transaction.execute(
            "UPDATE cards SET content_json = ?1, updated_at_unix_ms = ?2 WHERE card_id = ?3",
            params![to_json(replacement)?, now_unix_ms(), card_id.to_string()],
        )?;
        transaction.execute(INVALIDATE_CARD_HASH, [card_id.to_string()])?;
        transaction.commit()?;
        Ok(())
    }

    /// Commit only a new inert copy, even when a newer canonical descriptor
    /// makes the caller's full workspace snapshot unacceptable. Existing card
    /// payloads and generations are never rewritten by this operation.
    pub fn preserve_chat_copy(&self, copy: &RetainedChatCopy) -> Result<WorkspaceCommit> {
        copy.validate()?;
        let mut inner = self.lock_inner()?;
        ensure_open(&inner)?;
        let transaction = inner
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_current_descriptor_write(&transaction)?;
        let workspace = copy.workspace.to_string();
        let generation = select_generation(&transaction, SELECT_WORKSPACE_GENERATION, &workspace)?
            .ok_or_else(|| invalid_state!("Retained chat copy needs its existing workspace"))?;
        if !select_existence(&transaction, SELECT_WORKSPACE_EXISTENCE, &workspace)?
            .is_some_and(|existence| existence.is_open())
        {
            return Err(invalid_state!("Retained chat copy workspace is closed"));
        }
        let owner: Option<String> = transaction
            .query_row(
                SELECT_CARD_WORKSPACE,
                [copy.source_card.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        if owner.as_deref() != Some(workspace.as_str()) {
            return Err(invalid_state!(
                "Retained chat copy origin is outside this workspace"
            ));
        }
        let receipt_key = format!("workspace:{workspace}:retained_chat_copy:{}", copy.copy.id);
        use sha2::Digest;
        // A receipt verifies retries without retaining another hidden copy of
        // draft text or account configuration after an explicit discard.
        let digest = format!("{:x}", sha2::Sha256::digest(to_json(copy)?.as_bytes()));
        let mut manifest = load_workspace_manifest_connection(&transaction, copy.workspace)?
            .ok_or_else(|| invalid_state!("Retained chat copy workspace disappeared"))?;
        let existing = existing_cards(&transaction, &workspace)?;
        if let Some(receipt) = metadata(&transaction, &receipt_key)? {
            if receipt != digest
                || !existing
                    .get(&copy.copy.id)
                    .is_some_and(|card| card.existence.is_open())
                || load_card_connection(&transaction, copy.copy.id, &self.boot_id, None)?
                    .is_none_or(|card| card.kind != copy.copy.kind)
                || manifest.chat_drafts.get(&copy.copy.id) != Some(&copy.draft)
                || manifest
                    .chat_draft_attachments
                    .get(&copy.copy.id)
                    .map(Vec::as_slice)
                    .unwrap_or_default()
                    != copy.attachments.as_slice()
                || manifest.chat_draft_models.get(&copy.copy.id) != copy.draft_model.as_ref()
                || !manifest.local_only_cards.contains(&copy.copy.id)
                || manifest.pending_chat_admissions.get(&copy.copy.id) != Some(&copy.source)
                || !(manifest.card_scopes.contains_key(&copy.copy.id)
                    || manifest
                        .channels
                        .iter()
                        .any(|channel| channel.cards.contains(&copy.copy.id)))
            {
                return Err(invalid_state!(
                    "Retained chat copy retry changed its committed payload"
                ));
            }
            return Ok(WorkspaceCommit {
                generation,
                card_generations: existing
                    .into_iter()
                    .map(|(id, card)| (id, card.generation))
                    .collect(),
                refused: Vec::new(),
            });
        }
        if transaction
            .query_row(SELECT_CARD_WORKSPACE, [copy.copy.id.to_string()], |row| {
                row.get::<_, String>(0)
            })
            .optional()?
            .is_some()
        {
            return Err(invalid_state!(
                "Retained chat copy identity is already occupied"
            ));
        }
        let ordinal: usize = transaction.query_row(
            "SELECT coalesce(max(ordinal) + 1, 0) FROM cards WHERE workspace_id = ?1",
            [&workspace],
            |row| row.get(0),
        )?;
        let card_generation = save_card(
            &transaction,
            &workspace,
            ordinal,
            &copy.copy,
            0,
            None,
            now_unix_ms(),
        )?
        .generation;
        // Merge navigation from the current transaction, never from a captured
        // UI snapshot that could replace the canonical pane or unrelated edits.
        manifest
            .chat_drafts
            .insert(copy.copy.id, copy.draft.clone());
        if !copy.attachments.is_empty() {
            manifest
                .chat_draft_attachments
                .insert(copy.copy.id, copy.attachments.clone());
        }
        copy.project_draft_model(&mut manifest.chat_draft_models);
        manifest.local_only_cards.insert(copy.copy.id);
        manifest
            .pending_chat_admissions
            .insert(copy.copy.id, copy.source.clone());
        let mut state = WorkspaceState {
            id: copy.workspace,
            channels: manifest.channels,
            card_scopes: manifest.card_scopes.into(),
            ..WorkspaceState::default()
        };
        copy.project(&mut state)?;
        for (name, value) in [
            ("chat_drafts", ordered_map_json(&manifest.chat_drafts)?),
            (
                "chat_draft_attachments",
                ordered_map_json(&manifest.chat_draft_attachments)?,
            ),
            (
                "chat_draft_models",
                ordered_map_json(&manifest.chat_draft_models)?,
            ),
            (
                "local_only_cards",
                ordered_set_json(&manifest.local_only_cards)?,
            ),
            (
                "pending_chat_admissions",
                ordered_map_json(&manifest.pending_chat_admissions)?,
            ),
            (CHANNELS_FIELD, to_json(&state.channels)?),
            ("card_scopes", ordered_map_json(&state.card_scopes)?),
        ] {
            set_metadata(
                &transaction,
                &format!("workspace:{workspace}:navigation:{name}"),
                &value,
            )?;
        }
        set_metadata(&transaction, &receipt_key, &digest)?;
        let next = next_generation(generation, "workspace", copy.workspace)?;
        transaction.execute("UPDATE workspaces SET generation = ?1, updated_at_unix_ms = ?2 WHERE workspace_id = ?3", params![u64_to_i64(next, "workspace generation")?, now_unix_ms(), &workspace])?;
        let mut card_generations = existing
            .into_iter()
            .map(|(id, card)| (id, card.generation))
            .collect::<BTreeMap<_, _>>();
        card_generations.insert(copy.copy.id, card_generation);
        transaction.commit()?;
        Ok(WorkspaceCommit {
            generation: next,
            card_generations,
            refused: Vec::new(),
        })
    }

    pub fn save_project(&self, project: &ProjectState) -> Result<u64> {
        let mut inner = self.lock_inner()?;
        ensure_open(&inner)?;
        let transaction = inner
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let project_id = project.id.to_string();
        let actual = select_generation(&transaction, SELECT_PROJECT_GENERATION, &project_id)?;
        check_generation("project", project.id, project.generation, actual)?;
        reject_tombstone_resurrection(
            select_existence(&transaction, SELECT_PROJECT_EXISTENCE, &project_id)?,
            &project.existence,
            || invalid_state!("tombstoned project {} cannot be resurrected", project.id),
        )?;
        let next = next_generation(project.generation, "project", project.id)?;
        let written = transaction
            .prepare_cached(
                "INSERT INTO projects (
                    project_id, generation, name, repository_json, existence_json,
                    updated_at_unix_ms, kind_json
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(project_id) DO UPDATE SET
                    generation = excluded.generation,
                    name = excluded.name,
                    repository_json = excluded.repository_json,
                    kind_json = excluded.kind_json,
                    existence_json = excluded.existence_json,
                    updated_at_unix_ms = excluded.updated_at_unix_ms
                 WHERE name IS NOT excluded.name
                    OR repository_json IS NOT excluded.repository_json
                    OR kind_json IS NOT excluded.kind_json
                    OR existence_json IS NOT excluded.existence_json",
            )?
            .execute(params![
                project_id,
                u64_to_i64(next, "project generation")?,
                project.name,
                to_json(&project.repository)?,
                to_json(&project.existence)?,
                now_unix_ms(),
                to_json(&project.kind)?,
            ])?;
        transaction.commit()?;
        Ok(if written == 0 {
            project.generation
        } else {
            next
        })
    }

    pub fn load_project(&self, id: ProjectId) -> Result<Option<ProjectState>> {
        let inner = self.lock_inner()?;
        ensure_open(&inner)?;
        inner
            .connection
            .query_row(
                "SELECT generation, name, repository_json, existence_json, kind_json
                 FROM projects WHERE project_id = ?1",
                [id.to_string()],
                |row| {
                    let generation: i64 = row.get(0)?;
                    let name: String = row.get(1)?;
                    let repository: String = row.get(2)?;
                    let existence: String = row.get(3)?;
                    let kind: String = row.get(4)?;
                    Ok((generation, name, repository, existence, kind))
                },
            )
            .optional()?
            .map(|(generation, name, repository, existence, kind)| {
                Ok(ProjectState {
                    id,
                    generation: i64_to_u64(generation, "project generation")?,
                    name,
                    repository: from_json("project repository", &repository)?,
                    kind: from_json("project kind", &kind)?,
                    existence: from_json("project existence", &existence)?,
                })
            })
            .transpose()
    }

    pub fn list_projects(&self) -> Result<Vec<ProjectState>> {
        let inner = self.lock_inner()?;
        ensure_open(&inner)?;
        let mut statement = inner.connection.prepare(
            "SELECT project_id, generation, name, repository_json, existence_json, kind_json
             FROM projects
             ORDER BY updated_at_unix_ms DESC, project_id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
            ))
        })?;
        let mut projects = Vec::new();
        for row in rows {
            let (id, generation, name, repository, existence, kind) = row?;
            projects.push(ProjectState {
                id: parse_id("project", &id)?,
                generation: i64_to_u64(generation, "project generation")?,
                name,
                repository: from_json("project repository", &repository)?,
                kind: from_json("project kind", &kind)?,
                existence: from_json("project existence", &existence)?,
            });
        }
        Ok(projects)
    }

    pub fn save_worktree(&self, worktree: &WorktreeState) -> Result<u64> {
        let mut inner = self.lock_inner()?;
        ensure_open(&inner)?;
        let transaction = inner
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let worktree_id = worktree.id.to_string();
        let actual = select_generation(&transaction, SELECT_WORKTREE_GENERATION, &worktree_id)?;
        check_generation("worktree", worktree.id, worktree.generation, actual)?;
        // Unlike a card or project, a tombstoned worktree may reopen. Its id is
        // derived from its path and Git is the authority on what exists there,
        // so a worktree created where a deleted one lived is that identity
        // again, not a stale write resurrecting it. Refusing it would fail
        // every retry, and once retries ran out the writer would stop
        // scheduling later changes.
        let next = next_generation(worktree.generation, "worktree", worktree.id)?;
        let written = transaction
            .prepare_cached(
                "INSERT INTO worktrees (
                    worktree_id, project_id, generation, path_json, branch, existence_json,
                    updated_at_unix_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(worktree_id) DO UPDATE SET
                    project_id = excluded.project_id,
                    generation = excluded.generation,
                    path_json = excluded.path_json,
                    branch = excluded.branch,
                    existence_json = excluded.existence_json,
                    updated_at_unix_ms = excluded.updated_at_unix_ms
                 WHERE project_id IS NOT excluded.project_id
                    OR path_json IS NOT excluded.path_json
                    OR branch IS NOT excluded.branch
                    OR existence_json IS NOT excluded.existence_json",
            )?
            .execute(params![
                worktree_id,
                worktree.project_id.to_string(),
                u64_to_i64(next, "worktree generation")?,
                to_json(&worktree.path)?,
                worktree.branch,
                to_json(&worktree.existence)?,
                now_unix_ms(),
            ])?;
        transaction.commit()?;
        Ok(if written == 0 {
            worktree.generation
        } else {
            next
        })
    }

    pub fn load_worktree(&self, id: WorktreeId) -> Result<Option<WorktreeState>> {
        let inner = self.lock_inner()?;
        ensure_open(&inner)?;
        inner
            .connection
            .query_row(
                "SELECT project_id, generation, path_json, branch, existence_json
                 FROM worktrees WHERE worktree_id = ?1",
                [id.to_string()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, String>(4)?,
                    ))
                },
            )
            .optional()?
            .map(|(project_id, generation, path, branch, existence)| {
                Ok(WorktreeState {
                    id,
                    project_id: parse_id("project", &project_id)?,
                    generation: i64_to_u64(generation, "worktree generation")?,
                    path: from_json("worktree path", &path)?,
                    branch,
                    existence: from_json("worktree existence", &existence)?,
                })
            })
            .transpose()
    }

    pub fn list_worktrees(&self) -> Result<Vec<WorktreeState>> {
        let inner = self.lock_inner()?;
        ensure_open(&inner)?;
        let mut statement = inner.connection.prepare(
            "SELECT worktree_id, project_id, generation, path_json, branch, existence_json
             FROM worktrees
             ORDER BY updated_at_unix_ms DESC, worktree_id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, String>(5)?,
            ))
        })?;
        let mut worktrees = Vec::new();
        for row in rows {
            let (id, project_id, generation, path, branch, existence) = row?;
            worktrees.push(WorktreeState {
                id: parse_id("worktree", &id)?,
                project_id: parse_id("project", &project_id)?,
                generation: i64_to_u64(generation, "worktree generation")?,
                path: from_json("worktree path", &path)?,
                branch,
                existence: from_json("worktree existence", &existence)?,
            });
        }
        Ok(worktrees)
    }

    /// Lists only light manifests; card payloads, terminal recipes, browser
    /// histories, and transcripts remain untouched until explicitly loaded.
    pub fn list_workspaces(&self) -> Result<Vec<WorkspaceSummary>> {
        let inner = self.lock_inner()?;
        ensure_open(&inner)?;
        let mut statement = inner.connection.prepare(
            "SELECT w.workspace_id, w.generation, w.existence_json, w.focused_card_id,
                    w.updated_at_unix_ms,
                    SUM(CASE WHEN c.existence_json = '\"open\"' THEN 1 ELSE 0 END)
             FROM workspaces w
             LEFT JOIN cards c ON c.workspace_id = w.workspace_id
             WHERE w.workspace_id != ?1
             GROUP BY w.workspace_id
             ORDER BY w.updated_at_unix_ms DESC, w.workspace_id",
        )?;
        let rows = statement.query_map([TRANSCRIPT_ARCHIVE_WORKSPACE], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, i64>(5)?,
            ))
        })?;

        let mut summaries = Vec::new();
        for row in rows {
            let (id, generation, existence, focused, updated_at, open_cards) = row?;
            summaries.push(WorkspaceSummary {
                id: parse_id("workspace", &id)?,
                generation: i64_to_u64(generation, "workspace generation")?,
                existence: from_json("workspace existence", &existence)?,
                open_card_count: i64_to_usize(open_cards, "open card count")?,
                focused: focused
                    .as_deref()
                    .map(|value| parse_id("card", value))
                    .transpose()?,
                updated_at_unix_ms: updated_at,
            });
        }
        Ok(summaries)
    }

    pub fn load_workspace_manifest(&self, id: WorkspaceId) -> Result<Option<WorkspaceManifest>> {
        let mut inner = self.lock_inner()?;
        ensure_open(&inner)?;
        let transaction = inner.connection.transaction()?;
        let manifest = load_workspace_manifest_connection(&transaction, id)?;
        transaction.commit()?;
        Ok(manifest)
    }

    pub fn load_card(
        &self,
        id: CardId,
        proof: Option<&HostSessionProof>,
    ) -> Result<Option<CardState>> {
        let inner = self.lock_inner()?;
        ensure_open(&inner)?;
        load_card_connection(&inner.connection, id, &self.boot_id, proof)
    }

    pub fn has_returned_chat_queue(
        &self,
        origin: CardId,
        receipt: crate::model::ExitedQueueKey,
    ) -> Result<bool> {
        let inner = self.lock_inner()?;
        ensure_open(&inner)?;
        Ok(inner.connection.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM returned_chat_queues WHERE origin_card_id = ?1 AND source_terminal_id = ?2
                    AND queue_fingerprint = ?3
            )",
            params![origin.to_string(), receipt.0.to_string(), receipt.1.as_slice()],
            |row| row.get(0),
        )?)
    }

    pub fn saved_conversations(&self) -> Result<Vec<SavedConversation>> {
        let inner = self.lock_inner()?;
        ensure_open(&inner)?;
        let mut statement = inner.connection.prepare(
            "SELECT card_id, title, content_json, existence_json, updated_at_unix_ms
             FROM cards WHERE kind_tag = 'chat'
             ORDER BY updated_at_unix_ms DESC, card_id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)?,
            ))
        })?;
        let mut conversations = Vec::new();
        for row in rows {
            let parsed: Result<Option<SavedConversation>> = (|| {
                let (id, title, content, existence, updated_at_unix_ms) = row?;
                let session: crate::chat::Session = from_json("saved conversation", &content)?;
                if !session.has_valid_native_continuity() {
                    return Err(invalid_state!("Invalid saved native continuity"));
                }
                if session.launch.session_id.is_none() {
                    return Ok(None);
                }
                Ok(Some(SavedConversation {
                    card: parse_id("card", &id)?,
                    title,
                    session,
                    open: from_json::<Existence>("conversation existence", &existence)?.is_open(),
                    updated_at_unix_ms,
                }))
            })();
            match parsed {
                Ok(Some(conversation)) => conversations.push(conversation),
                Ok(None) => {}
                Err(error) => tracing::warn!(%error, "Skipping unreadable saved conversation"),
            }
        }
        Ok(conversations)
    }

    pub fn load_workspace(
        &self,
        id: WorkspaceId,
        proof: Option<&HostSessionProof>,
    ) -> Result<Option<WorkspaceState>> {
        Ok(self
            .load_workspace_restored(id, proof)?
            .map(|restored| restored.state))
    }

    /// Loads a workspace, tolerating individual cards that cannot be restored.
    ///
    /// Card decoding is fallible *per card*. One unreadable card — a terminal
    /// whose recipe row is gone, a payload written by a newer build, a browser
    /// history that no longer validates — used to abort the entire restore,
    /// which the shell then presents as an empty workspace with no projects and
    /// no worktrees, on every launch, with the cause never logged anywhere.
    /// Everything that decodes is now restored and every open card that did
    /// not is reported in [`RestoredWorkspace::warnings`] for the shell to
    /// surface. A closed card is only logged: nothing the user can see or do
    /// depends on it.
    ///
    /// A corrupt *manifest* is deliberately still all-or-nothing. That is a
    /// different class of failure: without a trustworthy manifest there is no
    /// card list, ordering, focus, or channel layout to restore cards *into*, so
    /// a partial result could not be distinguished from the user's real
    /// workspace and the next save would commit it over the intact rows.
    ///
    /// The record of an open card left out here stays as stored: open, with
    /// the content that could not be decoded, which a later build that can
    /// decode it restores. The window never held the card, so a snapshot that
    /// leaves it out has not closed it, and the save path does not tombstone
    /// it. Where it sits in the workspace is not kept: the window's channels
    /// no longer list it. A copy of the card offered later, such as the pane a
    /// shared view still holds, replaces the record as an ordinary write
    /// against the generation reported in [`RestoredWorkspace::unrestored`].
    /// The failure is *reported* rather than swallowed, so the user learns a
    /// card is missing when it happens.
    pub fn load_workspace_restored(
        &self,
        id: WorkspaceId,
        proof: Option<&HostSessionProof>,
    ) -> Result<Option<RestoredWorkspace>> {
        let mut inner = self.lock_inner()?;
        ensure_open(&inner)?;
        let transaction = inner.connection.transaction()?;
        let Some(manifest) = load_workspace_manifest_connection(&transaction, id)? else {
            return Ok(None);
        };

        let mut cards = Vec::with_capacity(manifest.cards.len());
        let mut warnings = Vec::new();
        let mut unrestored = BTreeMap::new();
        for summary in &manifest.cards {
            match load_card_connection(&transaction, summary.id, &self.boot_id, proof) {
                Ok(Some(card)) => cards.push(card),
                Ok(None) => {
                    tracing::error!(
                        workspace = %id,
                        card = %summary.id,
                        "workspace manifest references a card row that no longer exists"
                    );
                    if summary.existence.is_open() {
                        warnings.push(RestoreWarning {
                            card: summary.id,
                            title: summary.title.clone(),
                            problem: RestoreProblem::Missing,
                        });
                    }
                }
                Err(error) => {
                    tracing::error!(
                        workspace = %id,
                        card = %summary.id,
                        kind = summary.kind.as_str(),
                        %error,
                        "card could not be restored and was left out of the workspace"
                    );
                    if summary.existence.is_open() {
                        warnings.push(RestoreWarning {
                            card: summary.id,
                            title: summary.title.clone(),
                            problem: RestoreProblem::Unreadable(error.to_string()),
                        });
                    }
                    if summary.existence.is_open()
                        || (summary.kind == PersistedCardKind::Chat
                            && is_snapshot_absence(&summary.existence))
                    {
                        unrestored.insert(summary.id, summary.generation);
                    }
                }
            }
        }
        // Resume lists history from every workspace. Load the compact
        // checkpoints along with that window's local draft state.
        let mut returned_chat_queues =
            BTreeMap::<CardId, BTreeMap<crate::model::ExitedQueueKey, _>>::new();
        {
            let mut statement = transaction
                .prepare("SELECT origin_card_id, source_terminal_id, queue_fingerprint FROM returned_chat_queues")?;
            let mut rows = statement.query([])?;
            while let Some(row) = rows.next()? {
                let origin = parse_id("retired queue origin", &row.get::<_, String>(0)?);
                let source = parse_id("retired queue source", &row.get::<_, String>(1)?);
                match (origin, source) {
                    (Ok(origin), Ok(source)) => {
                        returned_chat_queues
                            .entry(origin)
                            .or_default()
                            .insert((source, row.get::<_, [u8; 32]>(2)?), None);
                    }
                    (Err(error), _) | (_, Err(error)) => {
                        tracing::warn!(%error, "Skipping unreadable retired queue checkpoint");
                    }
                }
            }
        }
        transaction.commit()?;
        let offered = &mut inner.offered_cards.unrestored;
        offered.retain(|_, unrestored| unrestored.workspace != id);
        offered.extend(unrestored.iter().map(|(card, generation)| {
            (
                *card,
                UnrestoredCard {
                    workspace: id,
                    generation: *generation,
                },
            )
        }));

        let mut state = WorkspaceState {
            schema_version: manifest.schema_version,
            id: manifest.id,
            generation: manifest.generation,
            existence: manifest.existence,
            cards: cards.into(),
            focused: manifest.focused,
            active_worktree: manifest.active_worktree,
            worktree_focus: manifest.worktree_focus,
            project_order: manifest.project_order,
            channels: manifest.channels,
            active_channel: manifest.active_channel,
            card_scopes: manifest.card_scopes.into(),
            chat_drafts: manifest.chat_drafts,
            chat_draft_attachments: manifest.chat_draft_attachments,
            chat_draft_deliveries: manifest.chat_draft_deliveries,
            chat_draft_models: manifest.chat_draft_models,
            chat_waiting_messages: manifest.chat_waiting_messages,
            chat_update_held: manifest.chat_update_held,
            kept_chat_drafts: manifest.kept_chat_drafts,
            returned_chat_queues,
            stopping_chats: manifest.stopping_chats,
            pending_chat_close_acknowledgements: manifest.pending_chat_close_acknowledgements,
            pending_chat_pane_removals: manifest.pending_chat_pane_removals,
            pending_pane_closes: manifest.pending_pane_closes,
            agent_updates: manifest.agent_updates,
            workspace_history: manifest.workspace_history,
            repository_navigation: manifest.repository_navigation,
            workspace_model_identity: manifest.workspace_model_identity,
            local_only_cards: manifest.local_only_cards,
            pending_chat_admissions: manifest.pending_chat_admissions,
            pending_terminal_creations: manifest.pending_terminal_creations,
        };
        let open_chats = open_chat_sessions(&state.cards);
        state.chat_draft_deliveries.retain(|id, delivery| {
            open_chats
                .get(id)
                .is_some_and(|session| delivery.matches_session(session))
                && state
                    .chat_drafts
                    .get(id)
                    .is_some_and(|text| delivery.matches_draft(text))
                && state
                    .chat_draft_attachments
                    .get(id)
                    .is_none_or(Vec::is_empty)
        });

        state
            .pending_chat_admissions
            .retain(|id, source| open_chats.get(id).is_some_and(|open| **open == *source));
        state
            .chat_update_held
            .retain(|id, held| open_chats.contains_key(id) && !held.is_empty());
        state.chat_waiting_messages.retain(|id, queue| {
            let Some(source) = open_chats.get(id) else {
                return false;
            };
            queue.restored = queue
                .restored
                .take()
                .filter(|receipt| receipt.source == source.id);
            !queue.is_empty()
        });
        // A choice applies only to the draft it was made in. A replacement
        // committed before the snapshot that would have dropped the choice
        // does not inherit it.
        state.chat_draft_models.retain(|id, model| {
            open_chats
                .get(id)
                .is_some_and(|session| model.applies_to(session))
        });
        for (origin, draft) in &mut state.kept_chat_drafts {
            if draft
                .confirmed_waiting
                .as_ref()
                .and_then(|proof| proof.receipt_key())
                .is_some_and(|receipt| {
                    state
                        .returned_chat_queues
                        .get(origin)
                        .is_some_and(|queues| queues.contains_key(&receipt))
                })
            {
                draft.confirmed_waiting = None;
                draft.waiting.clear();
            }
        }
        // A closed chat's draft waits for that chat to reopen as another card.
        state
            .kept_chat_drafts
            .retain(|id, draft| !open_chats.contains_key(id) || draft.keeps_queue_at_origin());
        crate::model::KeptChatDraft::retain_recent(&mut state.kept_chat_drafts, now_unix_ms());
        if !warnings.is_empty() {
            retarget_dropped_cards(&mut state);
        }
        // A stored unread owner cannot keep a worktree in Attention when its
        // card failed to restore, was closed, or no longer belongs here.
        if !state.agent_updates.is_empty() {
            let open: HashSet<_> = state
                .cards
                .iter()
                .filter(|card| card.existence.is_open())
                .map(|card| card.id)
                .collect();
            state.agent_updates.retain(|card, _| open.contains(card));
        }
        Ok(Some(RestoredWorkspace {
            state,
            warnings,
            unrestored,
        }))
    }

    pub fn save_transcript_metadata(
        &self,
        terminal_id: TerminalId,
        metadata: &TranscriptMetadata,
        expected_generation: u64,
    ) -> Result<u64> {
        let mut inner = self.lock_inner()?;
        ensure_open(&inner)?;
        let transaction = inner
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id = terminal_id.to_string();
        let actual = select_generation(&transaction, SELECT_TRANSCRIPT_GENERATION, &id)?;
        check_generation("transcript", terminal_id, expected_generation, actual)?;
        let next = next_generation(expected_generation, "transcript", terminal_id)?;
        transaction
            .prepare_cached(
                "INSERT INTO transcript_metadata (
                    terminal_id, generation, path_json, byte_len, durable_offset,
                    updated_at_unix_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(terminal_id) DO UPDATE SET
                    generation = excluded.generation,
                    path_json = excluded.path_json,
                    byte_len = excluded.byte_len,
                    durable_offset = excluded.durable_offset,
                    updated_at_unix_ms = excluded.updated_at_unix_ms",
            )?
            .execute(params![
                id,
                u64_to_i64(next, "transcript generation")?,
                to_json(&metadata.path)?,
                u64_to_i64(metadata.byte_len, "transcript byte length")?,
                u64_to_i64(metadata.durable_offset, "transcript durable offset")?,
                metadata.updated_at_unix_ms,
            ])?;
        // The transcript path is part of the owning card's content fingerprint,
        // and this write bypassed the snapshot lane, so clear the fingerprint to
        // keep the "content_hash always describes the stored content" invariant
        // total. Without this, a later snapshot carrying the previous transcript
        // path could be skipped and silently leave the newer path in place.
        transaction.execute(INVALIDATE_CARD_HASH_BY_TERMINAL, [&id])?;
        transaction.commit()?;
        Ok(next)
    }

    pub fn load_transcript_metadata(
        &self,
        terminal_id: TerminalId,
    ) -> Result<Option<(u64, TranscriptMetadata)>> {
        let inner = self.lock_inner()?;
        ensure_open(&inner)?;
        inner
            .connection
            .query_row(
                "SELECT generation, path_json, byte_len, durable_offset, updated_at_unix_ms
                 FROM transcript_metadata WHERE terminal_id = ?1",
                [terminal_id.to_string()],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, i64>(4)?,
                    ))
                },
            )
            .optional()?
            .map(|(generation, path, byte_len, durable_offset, updated_at)| {
                Ok((
                    i64_to_u64(generation, "transcript generation")?,
                    TranscriptMetadata {
                        path: from_json("transcript path", &path)?,
                        byte_len: i64_to_u64(byte_len, "transcript byte length")?,
                        durable_offset: i64_to_u64(durable_offset, "transcript durable offset")?,
                        updated_at_unix_ms: updated_at,
                        location: None,
                    },
                ))
            })
            .transpose()
    }

    pub fn begin_operation(&self, operation: &PendingOperation) -> Result<()> {
        self.begin_operation_replacing_worktree_creations(operation, &[])
    }

    /// Release the confirmed prior creations in the same transaction that
    /// reserves the replacement. The caller checks which journals belong to
    /// the missing worktree. A stale snapshot cannot release a changed row.
    pub(crate) fn begin_operation_replacing_worktree_creations(
        &self,
        operation: &PendingOperation,
        prior_creations: &[PendingOperation],
    ) -> Result<()> {
        if operation.status != PendingOperationStatus::Pending {
            return Err(invalid_state!(
                "new journal operations must have pending status"
            ));
        }
        let mut inner = self.lock_inner()?;
        ensure_open(&inner)?;
        let transaction = inner
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        // The write transaction closes the check/insert race across store connections.
        if operation.entity_kind == "worktree_creation" {
            for prior in prior_creations {
                // A replay of the same operation must still conflict.
                transaction.execute(
                    "DELETE FROM pending_operations
                     WHERE operation_id = ?1 AND operation_id != ?2
                     AND entity_kind = 'worktree_creation' AND status = 'applied'
                     AND payload_json = ?3",
                    params![
                        prior.id.to_string(),
                        operation.id.to_string(),
                        to_json(&prior.payload)?,
                    ],
                )?;
            }
            let occupied: bool = transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM pending_operations
                 WHERE entity_kind = ?1 AND entity_id = ?2 AND action = ?3
                 AND status != 'rolled_back')",
                params![operation.entity_kind, operation.entity_id, operation.action],
                |row| row.get(0),
            )?;
            if occupied {
                return Err(invalid_state!("worktree operation lease is occupied"));
            }
        }
        transaction.execute(
            "INSERT INTO pending_operations (
                operation_id, entity_kind, entity_id, action, base_generation, payload_json,
                status, created_at_unix_ms, updated_at_unix_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                operation.id.to_string(),
                operation.entity_kind,
                operation.entity_id,
                operation.action,
                u64_to_i64(operation.base_generation, "operation base generation")?,
                to_json(&operation.payload)?,
                operation.status.as_str(),
                operation.created_at_unix_ms,
                operation.updated_at_unix_ms,
            ],
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn resolve_operation(
        &self,
        id: OperationId,
        resolution: PendingOperationStatus,
    ) -> Result<()> {
        if !matches!(
            resolution,
            PendingOperationStatus::Applied | PendingOperationStatus::RolledBack
        ) {
            return Err(invalid_state!(
                "journal resolution must be applied or rolled_back"
            ));
        }
        let inner = self.lock_inner()?;
        ensure_open(&inner)?;
        let changed = inner.connection.execute(
            "UPDATE pending_operations
             SET status = ?1, updated_at_unix_ms = ?2
             WHERE operation_id = ?3 AND status IN ('pending', 'needs_reconciliation')",
            params![resolution.as_str(), now_unix_ms(), id.to_string()],
        )?;
        if changed == 0 {
            return Err(invalid_state!(
                "operation {id} is missing or already resolved"
            ));
        }
        Ok(())
    }

    /// Forgets an applied worktree creation, freeing its identity for a new
    /// one. Only an applied creation can be forgotten: anything unresolved
    /// still has effects to reconcile, and a rolled-back one holds nothing.
    pub fn release_worktree_creation(&self, id: OperationId) -> Result<()> {
        let inner = self.lock_inner()?;
        ensure_open(&inner)?;
        let changed = inner.connection.execute(
            "DELETE FROM pending_operations
             WHERE operation_id = ?1 AND entity_kind = 'worktree_creation'
             AND status = 'applied'",
            params![id.to_string()],
        )?;
        if changed == 0 {
            return Err(invalid_state!(
                "operation {id} is not an applied worktree creation"
            ));
        }
        Ok(())
    }

    /// Compare-and-swap the durable evidence and its generic journal status.
    /// A stale worker/reconciler must never overwrite newer evidence.
    pub fn update_operation(
        &self,
        id: OperationId,
        expected_payload: &Value,
        payload: &Value,
        status: PendingOperationStatus,
    ) -> Result<()> {
        let inner = self.lock_inner()?;
        ensure_open(&inner)?;
        let changed = inner.connection.execute(
            "UPDATE pending_operations SET payload_json = ?1, status = ?2,
             updated_at_unix_ms = ?3 WHERE operation_id = ?4 AND payload_json = ?5
             AND (status IN ('pending', 'needs_reconciliation')
                  OR (status = 'applied' AND ?2 = 'applied'))",
            params![
                to_json(payload)?,
                status.as_str(),
                now_unix_ms(),
                id.to_string(),
                to_json(expected_payload)?
            ],
        )?;
        if changed != 1 {
            return Err(invalid_state!("stale or resolved operation {id}"));
        }
        Ok(())
    }

    pub fn operations_requiring_reconciliation(&self) -> Result<Vec<PendingOperation>> {
        self.operation_rows(true, None)
    }

    pub fn journaled_worktree_operations(&self) -> Result<Vec<PendingOperation>> {
        self.operation_rows(false, None)
    }

    /// Read one creation without loading every retained journal into memory.
    pub fn journaled_worktree_operation(
        &self,
        id: OperationId,
    ) -> Result<Option<PendingOperation>> {
        Ok(self.operation_rows(false, Some(id))?.into_iter().next())
    }

    fn operation_rows(
        &self,
        unresolved_only: bool,
        id: Option<OperationId>,
    ) -> Result<Vec<PendingOperation>> {
        let inner = self.lock_inner()?;
        ensure_open(&inner)?;
        let mut statement = inner.connection.prepare(
            "SELECT operation_id, entity_kind, entity_id, action, base_generation, payload_json,
                    status, created_at_unix_ms, updated_at_unix_ms
             FROM pending_operations
             WHERE ((?1 AND status IN ('pending', 'needs_reconciliation'))
                OR (NOT ?1 AND entity_kind = 'worktree_creation'))
                AND (?2 IS NULL OR operation_id = ?2)
             ORDER BY created_at_unix_ms, operation_id",
        )?;
        let rows = statement.query_map(
            params![unresolved_only, id.map(|id| id.to_string())],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, i64>(7)?,
                    row.get::<_, i64>(8)?,
                ))
            },
        )?;
        let mut operations = Vec::new();
        for row in rows {
            let (id, entity_kind, entity_id, action, generation, payload, status, created, updated) =
                row?;
            operations.push(PendingOperation {
                id: parse_id("operation", &id)?,
                entity_kind,
                entity_id,
                action,
                base_generation: i64_to_u64(generation, "operation base generation")?,
                // Retain malformed bytes as data so one damaged payload does not
                // hide every other operation's recovery row.
                payload: serde_json::from_str(&payload).unwrap_or(Value::String(payload)),
                status: PendingOperationStatus::parse(&status)?,
                created_at_unix_ms: created,
                updated_at_unix_ms: updated,
            });
        }
        Ok(operations)
    }

    /// Records a clean shutdown and closes the store.
    ///
    /// There is no queue to flush here: the writer lane in `session` owns the
    /// debounce and calls [`StateStore::save_workspace`] directly, so anything
    /// still unwritten at this point is the caller's to persist first.
    pub fn shutdown(&self) -> Result<()> {
        let mut inner = self.lock_inner()?;
        ensure_open(&inner)?;
        let transaction = inner
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        set_metadata(&transaction, "clean_shutdown", "1")?;
        set_metadata(
            &transaction,
            "last_shutdown_unix_ms",
            &now_unix_ms().to_string(),
        )?;
        transaction.commit()?;
        // Fold the WAL back into the database and reset it to zero length.
        // Without this the sidecar keeps its high-water mark forever — a 400 KB
        // database was shipping a 4 MB WAL — and a checkpoint failure is not
        // worth failing a clean shutdown over, so it only warns.
        checkpoint_wal(&inner.connection);
        inner.closed = true;
        Ok(())
    }

    /// Truncates the WAL once it has grown past
    /// [`WAL_CHECKPOINT_THRESHOLD_BYTES`], so a session that runs for days does
    /// not keep a multi-megabyte sidecar around between shutdowns.
    ///
    /// Returns whether a checkpoint was attempted. Sizing the sidecar with one
    /// `stat` keeps the common case free: the writer lane calls this after a
    /// flush, and a checkpoint is real work that acquires the write lock.
    pub fn checkpoint_wal_if_large(&self) -> Result<bool> {
        let wal = sqlite_sidecar_path(&self.path, "-wal");
        let oversized = std::fs::symlink_metadata(&wal)
            .map(|metadata| metadata.is_file() && metadata.len() >= WAL_CHECKPOINT_THRESHOLD_BYTES)
            .unwrap_or(false);
        if !oversized {
            return Ok(false);
        }
        let inner = self.lock_inner()?;
        ensure_open(&inner)?;
        checkpoint_wal(&inner.connection);
        Ok(true)
    }

    /// Reclaims terminal transcript files nothing can account for any more.
    ///
    /// Transcripts are write-only diagnostics living beside the database, and
    /// nothing ever deleted them: a transcript whose terminal is gone stayed on
    /// disk forever, and a file written before the per-transcript cap existed
    /// was never reclaimed either. Measured on a normal installation this had
    /// reached 1.7 GB.
    ///
    /// `listing` must have been taken before `owners` was gathered. A
    /// transcript is created by its terminal's writer only after the daemon
    /// has reserved the terminal, and a window records the terminal some time
    /// after that, so owners read after the listing account for every file in
    /// it, where owners read first miss a terminal that started in between.
    /// This store's own terminals are read here, after the listing too.
    ///
    /// The policy, for each listed transcript:
    /// 1. one the daemon holds or is starting
    ///    ([`TranscriptOwners::resident`]) is never removed: its writer may
    ///    still append, and it never reopens a file that was unlinked under it;
    /// 2. one that neither the daemon nor any window database claims is
    ///    orphaned and removed, but only when every window database was read
    ///    ([`TranscriptOwners::every_window_read`]);
    /// 3. one larger than [`TranscriptRetention::max_file_bytes`] is removed;
    /// 4. if the remaining non-resident files exceed
    ///    [`TranscriptRetention::max_total_bytes`], the oldest of those go
    ///    until they fit.
    ///
    /// Nothing outside the listed directory can be touched: candidates come
    /// from one `read_dir` of it, each is a single path component joined onto
    /// it, and a symlink — for the directory itself or for any entry — is
    /// refused rather than followed. Files that are not `<terminal-id>.log` are
    /// left alone; this directory is not assumed to be exclusively ours.
    pub fn prune_transcripts(
        &self,
        listing: TranscriptListing,
        mut owners: TranscriptOwners,
        retention: TranscriptRetention,
    ) -> Result<TranscriptPruneReport> {
        owners.add_window(self.claimed_transcript_names()?);
        Ok(listing.prune(&owners, retention))
    }

    /// The transcript claims from this store's terminals and conversations.
    /// See [`read_claimed_transcript_names`].
    pub fn claimed_transcript_names(&self) -> Result<TranscriptClaims> {
        let inner = self.lock_inner()?;
        ensure_open(&inner)?;
        collect_claimed_transcript_names(&inner.connection, &self.path)
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn audit_writer_holds_connection(&self) -> bool {
        matches!(
            self.inner.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        )
    }

    fn lock_inner(&self) -> Result<MutexGuard<'_, StoreInner>> {
        self.inner.lock().map_err(|_| StoreError::MutexPoisoned)
    }
}

impl Drop for StateStore {
    fn drop(&mut self) {
        // A store that was never cleanly shut down — a discarded window, a
        // failed startup, a test fixture — still leaves its WAL behind, so the
        // truncating checkpoint happens here too. `shutdown` already did it and
        // marked the store closed, which is what keeps this from repeating it.
        let Ok(inner) = self.inner.lock() else {
            return;
        };
        if !inner.closed {
            checkpoint_wal(&inner.connection);
        }
    }
}

/// How much WAL the writer lane tolerates before folding it back into the
/// database.
///
/// SQLite's own auto-checkpoint keeps the WAL near 1000 pages but never shrinks
/// the file, so the sidecar sits at its high-water mark for the life of the
/// process. Truncating above 8 MiB bounds that without making the write lock
/// contended: a quiet session never reaches it, and a busy one pays one
/// checkpoint per 8 MiB of committed frames.
const WAL_CHECKPOINT_THRESHOLD_BYTES: u64 = 8 * 1024 * 1024;

/// Folds the WAL back into the database and resets it to zero length,
/// reporting rather than propagating failure.
///
/// Checkpointing is pure housekeeping: every commit is already durable in the
/// WAL, so a checkpoint that loses a race with another connection's reader must
/// not turn into a save or shutdown error. `PRAGMA wal_checkpoint` reports that
/// race in its `busy` column instead of failing, which is why the row is read.
fn checkpoint_wal(connection: &Connection) {
    let outcome = connection.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, i64>(2)?,
        ))
    });
    match outcome {
        Ok((0, frames, checkpointed)) => {
            tracing::debug!(frames, checkpointed, "checkpointed the session WAL");
        }
        Ok((_, frames, checkpointed)) => {
            tracing::warn!(
                frames,
                checkpointed,
                "session WAL checkpoint was blocked by another reader; the WAL was left in place"
            );
        }
        Err(error) => {
            tracing::warn!(%error, "session WAL checkpoint failed");
        }
    }
}

/// Suffix of a terminal transcript file, as written by the terminal host.
const TRANSCRIPT_SUFFIX: &str = ".log";

const PRIOR_TERMINAL_OUTPUT_PREFIX: &str = "prior_terminal_output_v1:";

// A closed workspace used only by the transcript census. Older readers already
// skip closed workspaces at restore and read archived terminal payloads at prune.
const TRANSCRIPT_ARCHIVE_WORKSPACE: &str = "00000000-0000-0000-0000-000000000000";

// Pre-release writers omitted two fields v0.2.4 requires for archived terminals.
const COMPACT_TERMINAL_ARCHIVE: &str = "kind_tag = 'terminal'
    AND CASE WHEN json_valid(content_json) THEN
        json_type(content_json, '$.id') = 'text'
        AND json_type(content_json, '$.transcript_path') IN ('null', 'text')
        AND json_type(content_json, '$.launch') IS NULL
        AND json_type(content_json, '$.continuity') IS NULL
    ELSE 0 END";

/// An attempt that can own both its default log and a separately recorded path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PriorTerminalTranscript {
    pub terminal_id: TerminalId,
    pub path: Option<PathBuf>,
}

#[derive(serde::Deserialize)]
struct SavedPriorTerminalOutput {
    terminal_id: TerminalId,
    paths: BTreeSet<PathBuf>,
}

#[derive(serde::Deserialize)]
struct ArchivedTerminalTranscript {
    id: TerminalId,
    transcript_path: Option<PathBuf>,
}

/// The name pruning knows a transcript by: `<name>` of its `<name>.log` file.
///
/// A terminal's transcript is usually named for the terminal, but not always:
/// a terminal returned from a conversation keeps appending to the transcript
/// of the terminal the conversation started from. So owners claim the names of
/// the files they write, as well as their own ids.
pub fn transcript_name(path: &Path) -> Option<&str> {
    path.file_name()?
        .to_str()?
        .strip_suffix(TRANSCRIPT_SUFFIX)
        .filter(|name| !name.is_empty())
}

fn lock_window_snapshots(operation: i32) -> Result<crate::instance::OwnedLock> {
    let primary = crate::instance::window_database_path(crate::instance::PRIMARY_WINDOW)?;
    let directory = primary
        .parent()
        .ok_or_else(|| invalid_state!("window database has no parent"))?;
    prepare_private_directory(directory)?;
    Ok(crate::instance::owned_lock(
        &directory.join("window-snapshot-copy.lock"),
        operation,
    )?)
}

/// An applied close can be acknowledged when no saved window still needs to
/// read its outcome. Exclude snapshot copies until the inventory is complete.
/// A later copy cannot inherit one of the remaining IDs, and new closes use
/// fresh IDs. The client checks this on the machine that owns the windows,
/// including when their daemon runs on another device.
pub fn releasable_chat_close_receipts(
    mut receipts: BTreeSet<uuid::Uuid>,
) -> Result<BTreeSet<uuid::Uuid>> {
    let _scan = lock_window_snapshots(libc::LOCK_EX | libc::LOCK_NB)?;
    for path in crate::instance::window_database_paths()? {
        if receipts.is_empty() {
            break;
        }
        exclude_claimed_chat_close_receipts(&path, &mut receipts)?;
    }
    Ok(receipts)
}

fn exclude_claimed_chat_close_receipts(
    path: &Path,
    candidates: &mut BTreeSet<uuid::Uuid>,
) -> Result<()> {
    if let Err(error) = std::fs::symlink_metadata(path) {
        return match error.kind() {
            io::ErrorKind::NotFound => Ok(()),
            _ => Err(error.into()),
        };
    }
    let connection = Connection::open_with_flags(
        crate::secure_file::sqlite_path(path),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    // A contended store defers the ACK. Avoid holding up named-window
    // publication behind the ordinary writer's much longer busy timeout.
    connection.busy_timeout(Duration::from_millis(100))?;
    let mut statement = connection.prepare(
        "SELECT value FROM metadata WHERE key GLOB 'workspace:*:navigation:stopping_chats'",
    )?;
    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    #[derive(serde::Deserialize)]
    struct PendingClose {
        close_receipt: Option<uuid::Uuid>,
    }
    for row in rows {
        let closes: Vec<PendingClose> = from_json("closed chats still stopping", &row?)?;
        for receipt in closes.into_iter().filter_map(|close| close.close_receipt) {
            candidates.remove(&receipt);
        }
        if candidates.is_empty() {
            break;
        }
    }
    Ok(())
}

/// The transcript names a window database still claims, read without opening
/// a second writable store: terminal IDs and the names of transcript paths
/// recorded by terminals and chats. An unreadable row leaves the claims
/// incomplete, while the claims from other rows remain available.
///
/// Every window has its own database and they all share one transcript
/// directory, so pruning has to ask every database before it can call a
/// transcript orphaned. The connection is read-only and `NOFOLLOW`, exactly
/// like [`StateStore::copy_snapshot`]: it never migrates, reconciles, or
/// writes to a database another window owns.
pub fn read_claimed_transcript_names(path: &Path) -> Result<TranscriptClaims> {
    let connection = Connection::open_with_flags(
        crate::secure_file::sqlite_path(path),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    connection.busy_timeout(DEFAULT_BUSY_TIMEOUT)?;
    collect_claimed_transcript_names(&connection, path)
}

/// Claims for startup pruning, also making prior attempts saved by an
/// intermediate build visible to older pruners. This maintains only the
/// transcript archive and does not reconcile or restore the other window.
pub fn read_claimed_transcript_names_for_pruning(path: &Path) -> Result<TranscriptClaims> {
    let claims = read_claimed_transcript_names(path)?;
    if claims.has_legacy_prior_output
        && let Err(error) = backfill_peer_prior_terminal_output(path)
    {
        tracing::warn!(
            database = %path.display(),
            %error,
            "could not preserve prior terminal output for older builds"
        );
    }
    Ok(claims)
}

/// Read navigation identities without migrating or acquiring another window's
/// writer. Closed chats remain navigable through the conversation resume path.
pub fn read_navigable_session_ids(path: &Path) -> Result<Vec<TerminalId>> {
    let mut connection = Connection::open_with_flags(
        crate::secure_file::sqlite_path(path),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    connection.busy_timeout(DEFAULT_BUSY_TIMEOUT)?;
    let transaction = connection.transaction()?;
    let mut statement = transaction.prepare(
        "SELECT c.kind_tag, c.content_json, c.existence_json, t.terminal_id
         FROM cards c LEFT JOIN terminal_recipes t ON t.card_id = c.card_id
         WHERE c.kind_tag IN ('chat', 'terminal') AND c.workspace_id != ?1",
    )?;
    let rows = statement.query_map([TRANSCRIPT_ARCHIVE_WORKSPACE], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<String>>(3)?,
        ))
    })?;
    let mut ids = Vec::new();
    for row in rows {
        let identity: Result<Option<TerminalId>> = (|| {
            let (kind, content, existence, terminal) = row?;
            let open = from_json::<Existence>("session existence", &existence)?.is_open();
            match kind.as_str() {
                "terminal" if open => terminal.map(|id| parse_id("terminal", &id)).transpose(),
                "chat" => {
                    #[derive(serde::Deserialize)]
                    struct Identity {
                        id: TerminalId,
                        launch: LaunchIdentity,
                    }
                    #[derive(serde::Deserialize)]
                    struct LaunchIdentity {
                        session_id: Option<String>,
                    }
                    let Some(content) = content else {
                        return Ok(None);
                    };
                    let identity = from_json::<Identity>("chat identity", &content)?;
                    Ok((open || identity.launch.session_id.is_some()).then_some(identity.id))
                }
                _ => Ok(None),
            }
        })();
        match identity {
            Ok(Some(id)) => ids.push(id),
            Ok(None) => {}
            Err(error) => tracing::warn!(%error, "Skipping unreadable saved session identity"),
        }
    }
    Ok(ids)
}

/// The saved chat descriptors that can still refer to stopped update history.
/// Closing a card or its workspace does not remove it from saved conversations.
/// Unlike navigation, deletion must abort when a descriptor cannot be read.
#[cfg(feature = "host")]
pub fn read_saved_chat_ids_with_budget(
    path: &Path,
    budget: &mut MigrationInspectionBudget,
) -> Result<Vec<TerminalId>> {
    #[derive(serde::Deserialize)]
    struct Identity {
        id: TerminalId,
    }

    budget.check_deadline()?;
    let connection = Connection::open_with_flags(
        crate::secure_file::sqlite_path(path),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    connection.busy_timeout(Duration::from_millis(100))?;
    let mut statement = connection.prepare(
        "SELECT CASE WHEN length(CAST(content_json AS BLOB)) <= 4194304 THEN content_json END
         FROM cards WHERE kind_tag = 'chat'",
    )?;
    let mut rows = statement.query([])?;
    let mut ids = Vec::new();
    while let Some(row) = rows.next()? {
        let content = row
            .get_ref(0)?
            .as_bytes()
            .map_err(|error| StoreError::corrupt_row("saved conversation identity", error))?;
        budget.reserve_bytes(content.len() as u64)?;
        // The floor can match a saved descriptor from before the provider
        // confirmed its conversation ID. The allocation ID is enough to keep it.
        ids.push(from_json_bytes::<Identity>("saved conversation identity", content)?.id);
    }
    budget.check_deadline()?;
    Ok(ids)
}

/// Saved ownership evidence from another window. Directory scopes are not
/// project identities: callers must classify them against current shared roots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SavedSessionOwner {
    Project(PathBuf),
    UnpublishedChannel { id: ChannelId, repository: PathBuf },
    Directory(PathBuf),
}

/// One budget spans all source windows. Per-row bounds alone would allow
/// thousands of individually valid descriptors to exhaust updater memory.
#[cfg(any(feature = "host", test))]
pub struct MigrationInspectionBudget {
    remaining_rows: usize,
    remaining_bytes: u64,
    deadline: Instant,
}

#[cfg(any(feature = "host", test))]
impl MigrationInspectionBudget {
    pub fn new(deadline: Instant) -> Self {
        Self {
            remaining_rows: crate::upgrade::handoff::MAX_SESSIONS,
            remaining_bytes: 64 * 1024 * 1024,
            deadline,
        }
    }

    fn check_deadline(&self) -> Result<()> {
        if Instant::now() >= self.deadline {
            return Err(invalid_state!(
                "Saved pane inspection exceeded its bounded budget"
            ));
        }
        Ok(())
    }

    fn reserve_bytes(&mut self, bytes: u64) -> Result<()> {
        self.check_deadline()?;
        if bytes > self.remaining_bytes {
            return Err(invalid_state!(
                "Saved pane inventory exceeds the migration inspection limit"
            ));
        }
        self.remaining_bytes -= bytes;
        Ok(())
    }

    fn reserve(&mut self, bytes: u64) -> Result<()> {
        self.check_deadline()?;
        if self.remaining_rows == 0 || bytes > self.remaining_bytes {
            return Err(invalid_state!(
                "Saved pane inventory exceeds the migration inspection limit"
            ));
        }
        self.remaining_rows -= 1;
        self.remaining_bytes -= bytes;
        Ok(())
    }
}

#[cfg(test)]
fn read_open_migration_sessions(path: &Path) -> Result<Vec<(CardId, CardKind)>> {
    read_open_migration_sessions_with_budget(
        path,
        &mut MigrationInspectionBudget::new(Instant::now() + Duration::from_secs(30)),
    )
}

/// Read exact open descriptors without migrating or writing a source database.
/// Refuse unreadable or over-budget rows instead of omitting recovery work.
#[cfg(test)]
pub(crate) fn read_open_migration_sessions_with_budget(
    path: &Path,
    budget: &mut MigrationInspectionBudget,
) -> Result<Vec<(CardId, CardKind)>> {
    Ok(read_labeled_migration_sessions_with_budget(path, budget)?
        .into_iter()
        .filter(|pane| !pane.inert)
        .map(|pane| (pane.card, pane.kind))
        .collect())
}

/// The saved presentation and exact descriptor share one read-only snapshot.
#[cfg(any(feature = "host", test))]
pub struct MigrationPane {
    pub card: CardId,
    pub kind: CardKind,
    pub label: crate::update::source_inspection::PaneLabel,
    pub inert: bool,
}

/// Persisted sidebar roots, bounded independently of the saved pane inventory.
/// Ancestor lookup matches components, so `repo-other` is not inside `repo`.
#[cfg(any(feature = "host", test))]
fn migration_project_roots(
    transaction: &Transaction<'_>,
    budget: &mut MigrationInspectionBudget,
) -> Result<BTreeMap<PathBuf, String>> {
    let mut statement = transaction.prepare(
        "SELECT CASE WHEN length(CAST(p.name AS BLOB)) <= 65536 THEN p.name ELSE NULL END,
                CASE WHEN length(CAST(p.repository_json AS BLOB)) <= 65536 THEN p.repository_json ELSE NULL END,
                CASE WHEN length(CAST(p.existence_json AS BLOB)) <= 4096 THEN p.existence_json ELSE NULL END,
                CASE WHEN length(CAST(p.existence_json AS BLOB)) <= 4096 THEN p.existence_json ELSE NULL END,
                1
         FROM projects p
         UNION ALL
         SELECT CASE WHEN length(CAST(p.name AS BLOB)) <= 65536 THEN p.name ELSE NULL END,
                CASE WHEN length(CAST(w.path_json AS BLOB)) <= 65536 THEN w.path_json ELSE NULL END,
                CASE WHEN length(CAST(p.existence_json AS BLOB)) <= 4096 THEN p.existence_json ELSE NULL END,
                CASE WHEN length(CAST(w.existence_json AS BLOB)) <= 4096 THEN w.existence_json ELSE NULL END,
                0
         FROM worktrees w JOIN projects p ON p.project_id = w.project_id",
    )?;
    let mut rows = statement.query([])?;
    let mut roots = BTreeMap::new();
    let mut count = 0;
    while let Some(row) = rows.next()? {
        budget.check_deadline()?;
        count += 1;
        if count > 16 * 1024 {
            return Err(invalid_state!(
                "Saved project roots exceed the migration inspection limit"
            ));
        }
        let name: String = row.get(0)?;
        let path: String = row.get(1)?;
        let project_existence: String = row.get(2)?;
        let root_existence: String = row.get(3)?;
        budget.reserve_bytes(
            (name.len() + path.len() + project_existence.len() + root_existence.len()) as u64,
        )?;
        if !from_json::<Existence>("project existence", &project_existence)?.is_open()
            || !from_json::<Existence>("worktree existence", &root_existence)?.is_open()
        {
            continue;
        }
        let path: PathBuf = from_json("project root", &path)?;
        let repository: bool = row.get(4)?;
        if repository
            && path.file_name().is_some_and(|name| name == ".git")
            && let Some(parent) = path.parent()
        {
            roots.insert(parent.to_owned(), name.clone());
        }
        roots.insert(path, name);
    }
    Ok(roots)
}

#[cfg(any(feature = "host", test))]
pub fn read_labeled_migration_sessions_with_budget(
    path: &Path,
    budget: &mut MigrationInspectionBudget,
) -> Result<Vec<MigrationPane>> {
    // Local presentation markers are not daemon authority. Read them under
    // the same snapshot and budget as their exact saved source descriptors.
    fn retained_metadata<T: serde::de::DeserializeOwned + Default>(
        transaction: &Transaction<'_>,
        workspace: WorkspaceId,
        name: &str,
        budget: &mut MigrationInspectionBudget,
    ) -> Result<T> {
        budget.check_deadline()?;
        let key = format!("workspace:{workspace}:navigation:{name}");
        let bytes: Option<u64> = transaction
            .query_row(
                "SELECT length(CAST(value AS BLOB)) FROM metadata WHERE key = ?1",
                [&key],
                |row| row.get(0),
            )
            .optional()?;
        let Some(bytes) = bytes else {
            return Ok(T::default());
        };
        if bytes > 4 * 1024 * 1024 {
            return Err(invalid_state!(
                "Saved pane admission metadata exceeds the migration inspection limit"
            ));
        }
        if bytes > budget.remaining_bytes {
            return Err(invalid_state!(
                "Saved pane inventory exceeds the migration inspection limit"
            ));
        }
        budget.remaining_bytes -= bytes;
        let value = metadata(transaction, &key)?
            .ok_or_else(|| invalid_state!("Saved pane admission metadata disappeared"))?;
        let value = from_json("saved pane admission metadata", &value)?;
        budget.check_deadline()?;
        Ok(value)
    }

    budget.check_deadline()?;
    let mut connection = Connection::open_with_flags(
        crate::secure_file::sqlite_path(path),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    connection.busy_timeout(Duration::from_millis(100))?;
    let transaction = connection.transaction()?;
    let version: u32 = transaction.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version > CURRENT_SCHEMA_VERSION {
        return Err(StoreError::UnsupportedSchema {
            found: version,
            supported: CURRENT_SCHEMA_VERSION,
        });
    }
    let (origin, listener, predecessor) = terminal_provenance_columns(version);
    let mut statement = transaction.prepare(&format!(
        "SELECT CASE WHEN length(CAST(c.card_id AS BLOB)) <= 128 THEN c.card_id ELSE NULL END, c.kind_tag,
         CASE WHEN length(CAST(c.content_json AS BLOB)) <= 4194304 THEN c.content_json ELSE NULL END,
         CASE WHEN length(CAST(c.existence_json AS BLOB)) <= 4096 THEN c.existence_json ELSE 'null' END,
         CASE WHEN length(CAST(w.existence_json AS BLOB)) <= 4096 THEN w.existence_json ELSE 'null' END,
         CASE WHEN c.kind_tag = 'chat' THEN length(CAST(c.content_json AS BLOB))
         ELSE (SELECT length(CAST(r.terminal_id AS BLOB)) + length(CAST(r.recipe_json AS BLOB))
                    + length(CAST(r.continuity_json AS BLOB)) + coalesce(length(CAST(r.resume_hint AS BLOB)),0)
                    + coalesce(length(CAST({origin} AS BLOB)),0) + coalesce(length(CAST({listener} AS BLOB)),0)
                    + coalesce(length(CAST({predecessor} AS BLOB)),0) + coalesce(length(CAST(t.path_json AS BLOB)),0)
               FROM terminal_recipes r LEFT JOIN transcript_metadata t ON t.terminal_id=r.terminal_id WHERE r.card_id=c.card_id)
         END,
         CASE WHEN length(CAST(w.workspace_id AS BLOB)) <= 128 THEN w.workspace_id ELSE NULL END,
         CASE WHEN length(CAST(c.title AS BLOB)) <= 65536 THEN c.title ELSE NULL END
         FROM cards c JOIN workspaces w ON w.workspace_id = c.workspace_id
         WHERE c.kind_tag IN ('chat', 'terminal') AND c.workspace_id != ?1 ORDER BY c.card_id"
    ))?;
    let mut rows = statement.query([TRANSCRIPT_ARCHIVE_WORKSPACE])?;
    let mut sessions = Vec::new();
    let mut retained =
        HashMap::<WorkspaceId, (HashSet<CardId>, HashMap<CardId, crate::chat::Session>)>::new();
    let mut channel_names = HashMap::<WorkspaceId, Vec<ProjectChannel>>::new();
    let mut project_names = HashMap::<ProjectId, (String, String)>::new();
    let mut card_scopes = HashMap::<WorkspaceId, HashMap<CardId, PathBuf>>::new();
    let mut project_roots = None;
    while let Some(row) = rows.next()? {
        budget.check_deadline()?;
        let existence: String = row.get(3)?;
        let workspace: String = row.get(4)?;
        if !from_json::<Existence>("migration card existence", &existence)?.is_open()
            || !from_json::<Existence>("migration workspace existence", &workspace)?.is_open()
        {
            continue;
        }
        let bytes: u64 = row.get(5)?;
        // Reserve before allocating the descriptor's JSON or normalized fields.
        budget.reserve(bytes)?;
        let card: String = row.get(0)?;
        let kind: String = row.get(1)?;
        let content: Option<String> = row.get(2)?;
        let card = parse_id("migration card", &card)?;
        let session = read_migration_session_at(&transaction, card, &kind, content.as_deref())?;
        let mut inert = false;
        if let CardKind::Chat(source) = &session {
            let workspace: String = row.get(6)?;
            let workspace = parse_id("migration workspace", &workspace)?;
            let (local, pending) = match retained.entry(workspace) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let local =
                        retained_metadata(&transaction, workspace, "local_only_cards", budget)?;
                    let pending = retained_metadata(
                        &transaction,
                        workspace,
                        "pending_chat_admissions",
                        budget,
                    )?;
                    entry.insert((local, pending))
                }
            };
            // A shared cache awaiting authority may still name a hosted actor.
            // Only a deliberately retained local copy with an exact source
            // marker is inert text rather than required hosted migration.
            if local.contains(&card) && pending.get(&card) == Some(source) {
                if !source.has_valid_native_continuity()
                    || (source.owned_codex_listener.is_some() && !source.owns_codex_listener())
                {
                    return Err(invalid_state!(
                        "Retained saved pane has invalid native continuity"
                    ));
                }
                inert = true;
            }
        }
        let workspace: String = row.get(6)?;
        let workspace = parse_id("migration workspace", &workspace)?;
        let title: String = row.get(7)?;
        budget.reserve_bytes(title.len() as u64)?;
        if let std::collections::hash_map::Entry::Vacant(entry) = channel_names.entry(workspace) {
            entry.insert(retained_metadata(
                &transaction,
                workspace,
                CHANNELS_FIELD,
                budget,
            )?);
        }
        let channel = channel_names.get(&workspace).and_then(|channels| {
            channels
                .iter()
                .find(|channel| channel.cards.contains(&card))
        });
        let project = if let Some(channel) = channel {
            if let std::collections::hash_map::Entry::Vacant(entry) =
                project_names.entry(channel.project_id)
            {
                let project: Option<(String, String)> = transaction.query_row(
                    "SELECT CASE WHEN length(CAST(name AS BLOB)) <= 65536 THEN name ELSE NULL END,
                     CASE WHEN length(CAST(repository_json AS BLOB)) <= 65536 THEN repository_json ELSE NULL END
                     FROM projects WHERE project_id = ?1",
                    [channel.project_id.to_string()], |row| Ok((row.get(0)?, row.get(1)?)),
                ).optional()?;
                let (name, default_channel) = if let Some((name, repository_json)) = project {
                    budget.reserve_bytes((name.len() + repository_json.len()) as u64)?;
                    let repository: PathBuf = from_json("project repository", &repository_json)?;
                    let primary = if repository.file_name().is_some_and(|name| name == ".git") {
                        repository.parent().unwrap_or(&repository)
                    } else {
                        &repository
                    };
                    let branch: Option<String> = transaction.query_row(
                        "SELECT CASE WHEN length(CAST(branch AS BLOB)) <= 65536 THEN branch ELSE NULL END FROM worktrees
                         WHERE project_id = ?1 AND path_json IN (?2, ?3) LIMIT 1",
                        params![channel.project_id.to_string(), repository_json, to_json(&primary)?],
                        |row| row.get(0),
                    ).optional()?.flatten();
                    if let Some(branch) = &branch {
                        budget.reserve_bytes(branch.len() as u64)?;
                    }
                    let default_channel = branch
                        .map(|branch| {
                            format!(
                                "New channel · {}",
                                branch.strip_prefix("refs/heads/").unwrap_or(&branch)
                            )
                        })
                        .unwrap_or_else(|| "New channel".into());
                    (name, default_channel)
                } else {
                    ("Unknown project".into(), "New channel".into())
                };
                entry.insert((name, default_channel));
            }
            project_names
                .get(&channel.project_id)
                .map(|(name, _)| name.as_str())
                .unwrap_or("Unknown project")
        } else {
            if let std::collections::hash_map::Entry::Vacant(entry) = card_scopes.entry(workspace) {
                entry.insert(retained_metadata(
                    &transaction,
                    workspace,
                    "card_scopes",
                    budget,
                )?);
            }
            if project_roots.is_none() {
                project_roots = Some(migration_project_roots(&transaction, budget)?);
            }
            let roots = project_roots
                .as_ref()
                .expect("project roots were just loaded");
            // An explicit saved scope names the pane's strip even if it was
            // moved there from another cwd. Never use the window's active strip.
            let scope = card_scopes
                .get(&workspace)
                .and_then(|scopes| scopes.get(&card));
            let directory = scope.unwrap_or_else(|| match &session {
                CardKind::Chat(source) => &source.launch.recipe.working_directory,
                CardKind::Terminal(source) => &source.launch.working_directory,
                _ => unreachable!(),
            });
            let project = if scope.is_some() {
                roots.get(directory)
            } else {
                directory
                    .ancestors()
                    .find_map(|ancestor| roots.get(ancestor))
            };
            project.map(String::as_str).unwrap_or_else(|| {
                directory
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("Unknown project")
            })
        };
        #[cfg(feature = "host")]
        let started = match &session {
            CardKind::Chat(source)
                if crate::update::source_inspection::is_untitled(&title, true) =>
            {
                crate::update::source_inspection::conversation_started(source)
            }
            CardKind::Terminal(source)
                if crate::update::source_inspection::is_untitled(&title, false) =>
            {
                crate::update::source_inspection::terminal_started(source)
            }
            _ => None,
        };
        #[cfg(not(feature = "host"))]
        let started = None;
        let label = crate::update::source_inspection::pane_label(
            &title,
            channel.map(|channel| {
                if channel.title.is_empty() {
                    project_names
                        .get(&channel.project_id)
                        .map(|(_, title)| title.as_str())
                        .unwrap_or("New channel")
                } else {
                    &channel.title
                }
            }),
            project,
            matches!(session, CardKind::Chat(_)),
            started,
        );
        sessions.push(MigrationPane {
            card,
            kind: session,
            label,
            inert,
        });
    }
    budget.check_deadline()?;
    Ok(sessions)
}

/// Decode the exact row inside an existing read-only inspection transaction.
/// Terminal ownership lives in normalized tables, not cards.content_json.
/// The caller must read and validate this card's kind/existence in that same
/// transaction; this helper never opens a store or changes its schema/state.
#[cfg(any(feature = "host", test))]
pub(crate) fn read_migration_session_at(
    connection: &Connection,
    card: CardId,
    kind: &str,
    content: Option<&str>,
) -> Result<CardKind> {
    const MAX_DESCRIPTOR_BYTES: usize = 4 * 1024 * 1024;
    match kind {
        "terminal" => {
            let version: u32 =
                connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
            if version > CURRENT_SCHEMA_VERSION {
                return Err(StoreError::UnsupportedSchema {
                    found: version,
                    supported: CURRENT_SCHEMA_VERSION,
                });
            }
            let (origin, listener, predecessor) = terminal_provenance_columns(version);
            // Check lengths in SQLite before allocating any descriptor fields
            // in Rust, including the nullable provenance and transcript path.
            let bounded:Option<bool>=connection.query_row(
                &format!("SELECT length(CAST(r.terminal_id AS BLOB)) + length(CAST(r.recipe_json AS BLOB))
                    + length(CAST(r.continuity_json AS BLOB)) + coalesce(length(CAST(r.resume_hint AS BLOB)),0)
                    + coalesce(length(CAST({origin} AS BLOB)),0) + coalesce(length(CAST({listener} AS BLOB)),0)
                    + coalesce(length(CAST({predecessor} AS BLOB)),0) + coalesce(length(CAST(t.path_json AS BLOB)),0) <= ?2
                 FROM terminal_recipes r LEFT JOIN transcript_metadata t ON t.terminal_id=r.terminal_id WHERE r.card_id=?1"),
                params![card.to_string(),MAX_DESCRIPTOR_BYTES as u64],|row|row.get(0)).optional()?;
            if bounded != Some(true) {
                return Err(StoreError::corrupt_row(
                    format!("migration terminal card {card}"),
                    "missing or oversized immutable descriptor",
                ));
            }
            load_terminal_record_at_schema(connection, card, version).map(CardKind::Terminal)
        }
        "chat" => from_json(
            "migration chat",
            content
                .filter(|value| value.len() <= MAX_DESCRIPTOR_BYTES)
                .ok_or_else(|| {
                    StoreError::corrupt_row(
                        format!("migration chat card {card}"),
                        "missing or oversized session descriptor",
                    )
                })?,
        )
        .map(CardKind::Chat),
        _ => Err(invalid_state!(
            "Migration inspection requires a saved native or terminal pane"
        )),
    }
}

/// Read one consistent snapshot without migrating or writing another window's
/// database. Only open cards with explicit navigation ownership contribute.
pub fn read_project_session_owners(path: &Path) -> Result<Vec<(TerminalId, SavedSessionOwner)>> {
    let mut connection = Connection::open_with_flags(
        crate::secure_file::sqlite_path(path),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    connection.busy_timeout(DEFAULT_BUSY_TIMEOUT)?;
    let transaction = connection.transaction()?;
    let mut projects = HashMap::<ProjectId, PathBuf>::new();
    let mut statement = transaction.prepare("SELECT project_id, repository_json FROM projects")?;
    for row in statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })? {
        let (id, path) = row?;
        projects.insert(
            parse_id("project", &id)?,
            from_json("project repository", &path)?,
        );
    }
    let mut statement =
        transaction.prepare("SELECT workspace_id FROM workspaces WHERE workspace_id != ?1")?;
    let ids = statement
        .query_map([TRANSCRIPT_ARCHIVE_WORKSPACE], |row| {
            row.get::<_, String>(0)
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut owners = Vec::new();
    for id in ids {
        let Some(manifest) =
            load_workspace_manifest_connection(&transaction, parse_id("workspace", &id)?)?
        else {
            continue;
        };
        if !manifest.existence.is_open() {
            continue;
        }
        // Keep conflicting saved memberships visible. UI restore normalizes
        // them, but removal must retain every foreign ownership claim.
        let channels: Vec<ProjectChannel> = metadata(
            &transaction,
            &format!("workspace:{id}:navigation:{CHANNELS_FIELD}"),
        )?
        .map(|value| from_json("workspace channels", &value))
        .transpose()?
        .unwrap_or_default();
        for card in manifest.cards.iter().filter(|card| {
            card.existence.is_open()
                && matches!(
                    card.kind,
                    PersistedCardKind::Terminal | PersistedCardKind::Chat
                )
        }) {
            let mut card_owners = Vec::new();
            for channel in channels
                .iter()
                .filter(|channel| channel.cards.contains(&card.id))
            {
                let repository = projects.get(&channel.project_id).ok_or_else(|| {
                    invalid_state!(
                        "channel {} refers to missing project {}",
                        channel.id,
                        channel.project_id
                    )
                })?;
                card_owners.push(if channel.shared {
                    SavedSessionOwner::Project(repository.clone())
                } else {
                    SavedSessionOwner::UnpublishedChannel {
                        id: channel.id,
                        repository: repository.clone(),
                    }
                });
            }
            if card_owners.is_empty()
                && let Some(directory) = manifest.card_scopes.get(&card.id)
            {
                card_owners.push(SavedSessionOwner::Directory(directory.clone()));
            }
            if card_owners.is_empty() {
                continue;
            }
            // Identity-only reads keep unopened older window schemas readable
            // when terminal recipes gain new fields in a later migration.
            let ids = match card.kind {
                PersistedCardKind::Terminal => {
                    let id: String = transaction.query_row(
                        "SELECT terminal_id FROM terminal_recipes WHERE card_id = ?1",
                        [card.id.to_string()],
                        |row| row.get(0),
                    )?;
                    vec![parse_id("terminal", &id)?]
                }
                PersistedCardKind::Chat => {
                    #[derive(serde::Deserialize)]
                    struct Identity {
                        id: TerminalId,
                    }
                    #[derive(serde::Deserialize)]
                    struct ChatIdentity {
                        id: TerminalId,
                        terminal: Option<Identity>,
                    }
                    let content: String = transaction.query_row(
                        "SELECT content_json FROM cards WHERE card_id = ?1",
                        [card.id.to_string()],
                        |row| row.get(0),
                    )?;
                    let chat: ChatIdentity = from_json("chat ownership", &content)?;
                    let mut ids = vec![chat.id];
                    if let Some(terminal) = chat.terminal {
                        ids.push(terminal.id);
                    }
                    ids
                }
                _ => unreachable!("only terminal and chat summaries were selected"),
            };
            for id in ids {
                owners.extend(card_owners.iter().cloned().map(|owner| (id, owner)));
            }
        }
    }
    Ok(owners)
}

/// One window's transcript claims, including whether all rows could be read.
#[derive(Debug, PartialEq, Eq)]
pub struct TranscriptClaims {
    names: HashSet<String>,
    complete: bool,
    has_legacy_prior_output: bool,
}

/// A recipe row can outlive its transcript metadata and vice versa. Read all
/// claims in one SQLite snapshot because a file's claim can move between rows.
fn collect_claimed_transcript_names(
    connection: &Connection,
    database: &Path,
) -> Result<TranscriptClaims> {
    let mut claims = TranscriptClaims {
        names: HashSet::new(),
        complete: true,
        has_legacy_prior_output: false,
    };
    let mut statement = connection.prepare(&format!(
        "SELECT 'recipe', terminal_id, NULL FROM terminal_recipes
         UNION ALL
         SELECT 'metadata', terminal_id, path_json FROM transcript_metadata
         UNION ALL
         SELECT CASE WHEN workspace_id = ?2 AND {COMPACT_TERMINAL_ARCHIVE}
                     THEN 'compact_terminal' ELSE kind_tag END,
                card_id, content_json FROM cards
         WHERE kind_tag = 'chat' OR (kind_tag = 'terminal' AND content_json IS NOT NULL)
         UNION ALL
         SELECT 'prior_output', key, value FROM metadata WHERE key GLOB ?1",
    ))?;
    let mut rows = statement.query(params![
        format!("{PRIOR_TERMINAL_OUTPUT_PREFIX}*"),
        TRANSCRIPT_ARCHIVE_WORKSPACE,
    ])?;
    while let Some(row) = rows.next()? {
        let kind: &str = row
            .get_ref(0)?
            .as_str()
            .map_err(|error| StoreError::corrupt_row("transcript claim kind", error))?;
        match claim_transcript_row(&mut claims.names, kind, row) {
            Ok(path) => {
                claims.has_legacy_prior_output |=
                    matches!(kind, "prior_output" | "compact_terminal");
                if let Some(name) = path.as_deref().and_then(transcript_name) {
                    claims.names.insert(name.to_owned());
                }
            }
            Err(_) => {
                claims.complete = false;
                let row_id = row.get::<_, String>(1).ok();
                tracing::warn!(
                    database = %database.display(),
                    kind,
                    ?row_id,
                    "unreadable transcript claim; skipping orphan removal for this pass"
                );
            }
        }
    }
    Ok(claims)
}

fn claim_transcript_row(
    claimed: &mut HashSet<String>,
    kind: &str,
    row: &rusqlite::Row<'_>,
) -> Result<Option<PathBuf>> {
    // Only decode ownership fields. Unrelated fields can differ across builds.
    #[derive(serde::Deserialize)]
    struct ConversationTranscript {
        terminal: Option<TerminalTranscript>,
    }
    #[derive(serde::Deserialize)]
    struct TerminalTranscript {
        transcript_path: Option<PathBuf>,
    }
    match kind {
        "recipe" => {
            claimed.insert(row.get(1)?);
            Ok(None)
        }
        "metadata" => {
            claimed.insert(row.get(1)?);
            Ok(Some(from_json_bytes(
                "transcript path",
                &column_bytes(row, 2)?,
            )?))
        }
        "prior_output" => {
            let prior: SavedPriorTerminalOutput =
                from_json_bytes("prior terminal output", &column_bytes(row, 2)?)?;
            claimed.insert(prior.terminal_id.to_string());
            claimed.extend(
                prior
                    .paths
                    .iter()
                    .filter_map(|path| transcript_name(path).map(str::to_owned)),
            );
            Ok(None)
        }
        "terminal" | "compact_terminal" => {
            let terminal: ArchivedTerminalTranscript =
                from_json_bytes("archived terminal", &column_bytes(row, 2)?)?;
            claimed.insert(terminal.id.to_string());
            Ok(terminal.transcript_path)
        }
        "chat" => {
            let conversation: ConversationTranscript =
                from_json_bytes("conversation", &column_bytes(row, 2)?)?;
            Ok(conversation
                .terminal
                .and_then(|terminal| terminal.transcript_path))
        }
        _ => unreachable!("the transcript claim query selects only known kinds"),
    }
}

/// What pruning may keep on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TranscriptRetention {
    /// Largest non-resident transcript kept. The default covers the writer's
    /// PTY byte cap plus one truncation marker.
    pub max_file_bytes: u64,
    /// Budget for transcripts the daemon does not hold. Resident transcripts
    /// may still be written and do not compete with saved files for space.
    pub max_total_bytes: u64,
}

impl Default for TranscriptRetention {
    fn default() -> Self {
        Self {
            max_file_bytes: DEFAULT_TRANSCRIPT_MAX_BYTES + TRANSCRIPT_TRUNCATED_MARKER.len() as u64,
            max_total_bytes: 128 << 20,
        }
    }
}

/// Who still needs a transcript, gathered after its directory was listed, as
/// [`transcript_name`]s.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TranscriptOwners {
    /// What the daemon's terminals and conversations hold or are starting.
    /// Their writers may still append, so no rule removes these.
    pub resident: HashSet<String>,
    /// What the window databases record.
    pub saved: HashSet<String>,
    /// Whether `saved` covers every window database. Every window keeps its
    /// own database but they all write into one transcript directory, so if
    /// one could not be read, a transcript nobody else claims may still belong
    /// to a terminal that window owns, and none is removed as orphaned.
    pub every_window_read: bool,
}

impl TranscriptOwners {
    /// Adds a window's claims. An unreadable row can claim any filename in the
    /// shared directory, so an incomplete census cannot prove orphanhood.
    pub fn add_window(&mut self, claims: TranscriptClaims) {
        self.saved.extend(claims.names);
        self.every_window_read &= claims.complete;
    }
}

/// What one pruning pass did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TranscriptPruneReport {
    pub removed_orphaned: usize,
    pub removed_oversized: usize,
    pub removed_for_budget: usize,
    pub retained: usize,
    pub retained_bytes: u64,
    /// Entries refused for being symlinks or otherwise not plain files. They
    /// are never removed and never followed.
    pub refused: usize,
}

impl TranscriptPruneReport {
    pub fn removed(&self) -> usize {
        self.removed_orphaned + self.removed_oversized + self.removed_for_budget
    }
}

/// The transcripts one scan of their directory found, before anyone was asked
/// who owns them; see [`StateStore::prune_transcripts`].
#[derive(Debug, Default)]
pub struct TranscriptListing {
    candidates: Vec<ListedTranscript>,
    /// Entries refused for being symlinks or otherwise not plain files.
    refused: usize,
}

#[derive(Debug)]
struct ListedTranscript {
    name: String,
    path: PathBuf,
    bytes: u64,
    modified: SystemTime,
}

impl TranscriptListing {
    /// Lists the `<terminal-id>.log` files in `directory`. A missing directory
    /// lists nothing: no transcript has been written there yet.
    pub fn scan(directory: &Path) -> Result<Self> {
        let mut listing = Self::default();
        match std::fs::symlink_metadata(directory) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(invalid_state!(
                    "transcript directory {} is a symbolic link",
                    directory.display()
                ));
            }
            Ok(metadata) if !metadata.is_dir() => {
                return Err(invalid_state!(
                    "transcript path {} is not a directory",
                    directory.display()
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(listing),
            Err(error) => return Err(error.into()),
        }

        for entry in std::fs::read_dir(directory)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(transcript) = transcript_name(Path::new(&name)) else {
                continue;
            };
            // `name` is a single component from this directory's own listing,
            // so joining it cannot escape the directory.
            let path = directory.join(&name);
            let metadata = match std::fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => {
                    tracing::warn!(path = %path.display(), %error, "could not inspect transcript");
                    listing.refused += 1;
                    continue;
                }
            };
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                tracing::warn!(
                    path = %path.display(),
                    "refusing to prune a transcript entry that is not a plain file"
                );
                listing.refused += 1;
                continue;
            }
            listing.candidates.push(ListedTranscript {
                name: transcript.to_owned(),
                path,
                bytes: metadata.len(),
                modified: metadata.modified().unwrap_or(UNIX_EPOCH),
            });
        }
        Ok(listing)
    }

    /// Whether the scan found no transcript to judge.
    pub fn is_empty(&self) -> bool {
        self.candidates.is_empty()
    }

    /// Entries the scan refused for being symlinks or otherwise not plain
    /// files, which no pass removes.
    pub fn refused(&self) -> usize {
        self.refused
    }

    fn prune(
        self,
        owners: &TranscriptOwners,
        retention: TranscriptRetention,
    ) -> TranscriptPruneReport {
        let mut report = TranscriptPruneReport {
            refused: self.refused,
            ..TranscriptPruneReport::default()
        };
        let mut evictable = Vec::new();
        for transcript in self.candidates {
            if owners.resident.contains(&transcript.name) {
                report.retained_bytes += transcript.bytes;
                report.retained += 1;
                continue;
            }
            if owners.every_window_read && !owners.saved.contains(&transcript.name) {
                if remove_transcript(&transcript.path, "its terminal no longer exists") {
                    report.removed_orphaned += 1;
                } else {
                    report.refused += 1;
                }
                continue;
            }
            if transcript.bytes > retention.max_file_bytes {
                if remove_transcript(&transcript.path, "it exceeds the per-transcript cap") {
                    report.removed_oversized += 1;
                } else {
                    report.refused += 1;
                }
                continue;
            }
            evictable.push(transcript);
        }

        let mut total = evictable.iter().map(|entry| entry.bytes).sum::<u64>();
        if total > retention.max_total_bytes {
            evictable.sort_by_key(|entry| entry.modified);
            for entry in &evictable {
                if total <= retention.max_total_bytes {
                    break;
                }
                if remove_transcript(&entry.path, "the transcript directory is over budget") {
                    total -= entry.bytes;
                    report.removed_for_budget += 1;
                } else {
                    report.refused += 1;
                }
            }
        }
        report.retained += evictable.len() - report.removed_for_budget;
        report.retained_bytes += total;
        report
    }
}

/// Unlinks one transcript, reporting whether it is gone.
///
/// A failure here is not fatal: the file simply stays, and the next pass tries
/// again. `remove_file` never follows a final symlink, and the caller has
/// already refused those anyway.
fn remove_transcript(path: &Path, reason: &str) -> bool {
    match std::fs::remove_file(path) {
        Ok(()) => {
            tracing::info!(path = %path.display(), reason, "pruned terminal transcript");
            true
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => true,
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "could not prune terminal transcript");
            false
        }
    }
}

fn sqlite_sidecar_path(path: &Path, suffix: &str) -> PathBuf {
    let mut sidecar = path.as_os_str().to_os_string();
    sidecar.push(suffix);
    PathBuf::from(sidecar)
}

// SQLite locks a database and its wal-index with POSIX advisory locks, and
// closing any descriptor of a file drops every such lock the process holds
// on it. A store's files are therefore checked by path, never opened: a
// descriptor opened and closed beside a live connection would leave that
// connection unlocked, free for another to checkpoint and delete its WAL.

/// Checks, without opening it, that the database at `path` is a private
/// regular file of this user.
fn enforce_private_database(path: &Path) -> io::Result<()> {
    if migrate_existing_private_file(path)? {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{} does not exist", path.display()),
        ))
    }
}

/// Checks, without opening them, whichever of the database's `-wal` and
/// `-shm` files exist.
fn enforce_sqlite_sidecars(path: &Path) -> io::Result<()> {
    for suffix in ["-wal", "-shm"] {
        migrate_existing_private_file(&sqlite_sidecar_path(path, suffix))?;
    }
    Ok(())
}

fn prepare_private_database(path: &Path) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    prepare_private_directory(parent)?;
    enforce_sqlite_sidecars(path)?;
    if !migrate_existing_private_file(path)? {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(PRIVATE_FILE_MODE)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        validate_and_privatize_open_file(path, &file)?;
    }
    Ok(())
}

fn ensure_open(inner: &StoreInner) -> Result<()> {
    if inner.closed {
        Err(StoreError::Closed)
    } else {
        Ok(())
    }
}

fn configure_connection(connection: &Connection, busy_timeout: Duration) -> Result<()> {
    connection.busy_timeout(busy_timeout)?;
    // `NORMAL` is the documented companion to WAL, and deliberately not `FULL`.
    // Under WAL a commit is durable across an application crash either way: the
    // committed frames are already in the WAL file and the next open replays
    // them. `FULL` only additionally survives a kernel panic or power loss, and
    // it buys that by forcing an fsync on every single commit — which this
    // application performs as often as every 250 ms while the user is simply
    // interacting with the UI. Losing the last quarter second of window layout
    // to a power cut is the right trade; do not "fix" this back to FULL.
    //
    // The two pragmas are coupled: `NORMAL` is only this safe *because* the
    // journal is WAL, so both are verified below rather than assumed.
    connection.execute_batch(
        "PRAGMA foreign_keys = ON;
         PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;",
    )?;

    verify_connection_profile(connection)
}

// Read-only verification: never repair a connection while admitting a writer.
fn verify_connection_profile(connection: &Connection) -> Result<()> {
    let foreign_keys: i64 =
        connection.pragma_query_value(None, "foreign_keys", |row| row.get(0))?;
    if foreign_keys != 1 {
        return Err(invalid_state!(
            "SQLite foreign key enforcement could not be enabled"
        ));
    }
    let journal_mode: String =
        connection.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
    if !journal_mode.eq_ignore_ascii_case("wal") {
        return Err(invalid_state!(
            "SQLite journal mode is `{journal_mode}`, but write-ahead logging is required"
        ));
    }
    // 0 = OFF, 1 = NORMAL, 2 = FULL, 3 = EXTRA.
    let synchronous: i64 = connection.pragma_query_value(None, "synchronous", |row| row.get(0))?;
    if synchronous != 1 {
        return Err(invalid_state!(
            "SQLite synchronous mode is {synchronous}, but NORMAL (1) is required"
        ));
    }
    Ok(())
}

// Descriptor CAS is a separate UI StateStore writer, not a Host Registry
// transaction. Its already-open connection may have waited behind a newer
// application. Read admission from THIS database under its actual writer
// reservation, before even the idempotent descriptor-return path. Never
// migrate, stamp or repair here. Other StateStore writers are not covered by
// this helper until they explicitly adopt it.
fn require_current_descriptor_write(transaction: &Transaction<'_>) -> Result<()> {
    if transaction.transaction_state(Some("main"))? != rusqlite::TransactionState::Write {
        return Err(invalid_state!(
            "Descriptor replacement requires the main StateStore writer reservation"
        ));
    }
    let found: u32 = transaction.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if found > CURRENT_SCHEMA_VERSION {
        return Err(StoreError::UnsupportedSchema {
            found,
            supported: CURRENT_SCHEMA_VERSION,
        });
    }
    if found != CURRENT_SCHEMA_VERSION {
        return Err(invalid_state!(
            "Descriptor replacement requires current StateStore schema {CURRENT_SCHEMA_VERSION}, found {found}"
        ));
    }
    verify_connection_profile(transaction)
}

fn migrate(connection: &mut Connection) -> Result<()> {
    let current: u32 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if current > CURRENT_SCHEMA_VERSION {
        return Err(StoreError::UnsupportedSchema {
            found: current,
            supported: CURRENT_SCHEMA_VERSION,
        });
    }
    if current == CURRENT_SCHEMA_VERSION {
        return Ok(());
    }

    // SQLite cannot alter a CHECK constraint. Rebuild its parent table with
    // foreign keys temporarily disabled outside the transaction, preserving
    // every child row and checking the complete graph before commit.
    connection.pragma_update(None, "foreign_keys", false)?;
    let result = (|| -> Result<()> {
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if current < 1 {
            migrate_to_v1(&transaction)?;
        }
        if current < 2 {
            migrate_to_v2(&transaction)?;
        }
        if current < 3 {
            migrate_to_v3(&transaction)?;
        }
        if current < 4 {
            migrate_to_v4(&transaction)?;
        }
        if current < 5 {
            transaction
                .execute_batch("ALTER TABLE terminal_recipes ADD COLUMN recovery_origin TEXT;")?;
        }
        if current < 6 {
            migrate_to_v6(&transaction)?;
        }
        if current < 7 {
            transaction.execute_batch(
                "ALTER TABLE projects ADD COLUMN kind_json TEXT NOT NULL DEFAULT '\"Git\"';",
            )?;
        }
        if current < 8 {
            transaction.execute_batch(
                "ALTER TABLE terminal_recipes ADD COLUMN owned_codex_listener TEXT;",
            )?;
        }
        if current < 9 {
            transaction.execute_batch(
                "CREATE TABLE review_cache (
                    repository TEXT NOT NULL,
                    number INTEGER NOT NULL CHECK(number > 0),
                    head TEXT NOT NULL,
                    viewer TEXT NOT NULL,
                    record TEXT NOT NULL,
                    saved_ms INTEGER NOT NULL,
                    byte_size INTEGER NOT NULL CHECK(byte_size >= 0),
                    write_epoch TEXT NOT NULL,
                    write_order INTEGER NOT NULL,
                    PRIMARY KEY(repository, number)
                 ) STRICT;
                 CREATE TABLE review_cache_files (
                    repository TEXT NOT NULL,
                    number INTEGER NOT NULL,
                    head TEXT NOT NULL,
                    path TEXT NOT NULL,
                    position INTEGER NOT NULL,
                    entry TEXT NOT NULL,
                    viewed INTEGER NOT NULL CHECK(viewed IN (0, 1)),
                    unverified INTEGER NOT NULL CHECK(unverified IN (0, 1)),
                    PRIMARY KEY(repository, number, head, path),
                    FOREIGN KEY(repository, number) REFERENCES review_cache(repository, number) ON DELETE CASCADE
                 ) STRICT;",
            )?;
        }
        if current < 10 {
            transaction.execute_batch(
                "CREATE TABLE cards_v10 (
                    card_id TEXT PRIMARY KEY NOT NULL,
                    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id),
                    ordinal INTEGER NOT NULL CHECK (ordinal >= 0),
                    generation INTEGER NOT NULL CHECK (generation >= 0),
                    title TEXT NOT NULL,
                    width_fraction REAL NOT NULL CHECK (width_fraction > 0.0),
                    existence_json TEXT NOT NULL,
                    kind_tag TEXT NOT NULL CHECK (kind_tag IN (
                        'terminal', 'chat', 'browser', 'pull_requests', 'repository',
                        'settings', 'accounts', 'automations')),
                    content_json TEXT,
                    updated_at_unix_ms INTEGER NOT NULL,
                    content_hash INTEGER
                 ) STRICT;
                 INSERT INTO cards_v10 SELECT * FROM cards;
                 DROP TABLE cards;
                 ALTER TABLE cards_v10 RENAME TO cards;
                 CREATE INDEX cards_workspace_order_idx ON cards(workspace_id, ordinal);",
            )?;
        }
        if current < 11 {
            transaction
                .execute_batch("ALTER TABLE terminal_recipes ADD COLUMN predecessor TEXT;")?;
        }
        // Version 12 is a reader-admission boundary for payloads in existing
        // columns. The v11 layout needs no additional DDL or data rewrite.
        if current < 13 {
            transaction.execute_batch(
                "CREATE TABLE cards_v13 (
                    card_id TEXT PRIMARY KEY NOT NULL,
                    workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id),
                    ordinal INTEGER NOT NULL CHECK (ordinal >= 0),
                    generation INTEGER NOT NULL CHECK (generation >= 0),
                    title TEXT NOT NULL,
                    width_fraction REAL NOT NULL CHECK (width_fraction > 0.0),
                    existence_json TEXT NOT NULL,
                    kind_tag TEXT NOT NULL CHECK (kind_tag IN (
                        'terminal', 'chat', 'browser', 'pull_requests', 'repository',
                        'settings', 'accounts', 'automations', 'work')),
                    content_json TEXT,
                    updated_at_unix_ms INTEGER NOT NULL,
                    content_hash INTEGER
                 ) STRICT;
                 INSERT INTO cards_v13 SELECT * FROM cards;
                 DROP TABLE cards;
                 ALTER TABLE cards_v13 RENAME TO cards;
                 CREATE INDEX cards_workspace_order_idx ON cards(workspace_id, ordinal);",
            )?;
        }
        if current < 14 {
            transaction.execute_batch(
                "CREATE TABLE returned_chat_queues (
                    origin_card_id TEXT NOT NULL REFERENCES cards(card_id) ON DELETE CASCADE,
                    source_terminal_id TEXT NOT NULL,
                    queue_fingerprint BLOB NOT NULL CHECK(length(queue_fingerprint) = 32),
                    PRIMARY KEY(origin_card_id, source_terminal_id, queue_fingerprint)
                 ) STRICT;",
            )?;
        }
        let violation = transaction
            .prepare("PRAGMA foreign_key_check")?
            .query([])?
            .next()?
            .is_some();
        if violation {
            return Err(invalid_state!("migration violates foreign keys"));
        }
        transaction.pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION)?;
        transaction.commit()?;
        Ok(())
    })();
    connection.pragma_update(None, "foreign_keys", true)?;
    result?;
    Ok(())
}

fn migrate_to_v1(transaction: &Transaction<'_>) -> Result<()> {
    transaction.execute_batch(
        "CREATE TABLE metadata (
            key TEXT PRIMARY KEY NOT NULL,
            value TEXT NOT NULL
         ) STRICT;

         CREATE TABLE projects (
            project_id TEXT PRIMARY KEY NOT NULL,
            generation INTEGER NOT NULL CHECK (generation >= 0),
            name TEXT NOT NULL,
            repository_json TEXT NOT NULL,
            existence_json TEXT NOT NULL,
            updated_at_unix_ms INTEGER NOT NULL
         ) STRICT;

         CREATE TABLE worktrees (
            worktree_id TEXT PRIMARY KEY NOT NULL,
            project_id TEXT NOT NULL REFERENCES projects(project_id),
            generation INTEGER NOT NULL CHECK (generation >= 0),
            path_json TEXT NOT NULL,
            branch TEXT,
            existence_json TEXT NOT NULL,
            updated_at_unix_ms INTEGER NOT NULL
         ) STRICT;

         CREATE TABLE workspaces (
            workspace_id TEXT PRIMARY KEY NOT NULL,
            generation INTEGER NOT NULL CHECK (generation >= 0),
            schema_version INTEGER NOT NULL CHECK (schema_version >= 0),
            existence_json TEXT NOT NULL,
            focused_card_id TEXT,
            updated_at_unix_ms INTEGER NOT NULL
         ) STRICT;

         CREATE TABLE cards (
            card_id TEXT PRIMARY KEY NOT NULL,
            workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id),
            ordinal INTEGER NOT NULL CHECK (ordinal >= 0),
            generation INTEGER NOT NULL CHECK (generation >= 0),
            title TEXT NOT NULL,
            width_fraction REAL NOT NULL CHECK (width_fraction > 0.0),
            existence_json TEXT NOT NULL,
            kind_tag TEXT NOT NULL CHECK (
                kind_tag IN ('terminal', 'browser', 'pull_requests', 'repository')
            ),
            content_json TEXT,
            updated_at_unix_ms INTEGER NOT NULL
         ) STRICT;

         CREATE TABLE terminal_recipes (
            terminal_id TEXT PRIMARY KEY NOT NULL,
            card_id TEXT UNIQUE NOT NULL REFERENCES cards(card_id),
            generation INTEGER NOT NULL CHECK (generation >= 0),
            recipe_json TEXT NOT NULL,
            continuity_json TEXT NOT NULL,
            resume_hint TEXT,
            updated_at_unix_ms INTEGER NOT NULL
         ) STRICT;

         CREATE TABLE transcript_metadata (
            terminal_id TEXT PRIMARY KEY NOT NULL REFERENCES terminal_recipes(terminal_id),
            generation INTEGER NOT NULL CHECK (generation >= 0),
            path_json TEXT NOT NULL,
            byte_len INTEGER NOT NULL CHECK (byte_len >= 0),
            durable_offset INTEGER NOT NULL CHECK (durable_offset >= 0),
            updated_at_unix_ms INTEGER NOT NULL
         ) STRICT;

         CREATE TABLE browser_restore (
            browser_id TEXT PRIMARY KEY NOT NULL,
            card_id TEXT UNIQUE NOT NULL REFERENCES cards(card_id),
            generation INTEGER NOT NULL CHECK (generation >= 0),
            current_url TEXT NOT NULL,
            history_json TEXT NOT NULL,
            history_index INTEGER NOT NULL CHECK (history_index >= 0),
            scroll_x REAL NOT NULL,
            scroll_y REAL NOT NULL,
            fidelity TEXT NOT NULL CHECK (fidelity IN ('history_and_scroll', 'url_only')),
            updated_at_unix_ms INTEGER NOT NULL
         ) STRICT;

         CREATE TABLE pending_operations (
            operation_id TEXT PRIMARY KEY NOT NULL,
            entity_kind TEXT NOT NULL,
            entity_id TEXT NOT NULL,
            action TEXT NOT NULL,
            base_generation INTEGER NOT NULL CHECK (base_generation >= 0),
            payload_json TEXT NOT NULL,
            status TEXT NOT NULL CHECK (
                status IN ('pending', 'needs_reconciliation', 'applied', 'rolled_back')
            ),
            created_at_unix_ms INTEGER NOT NULL,
            updated_at_unix_ms INTEGER NOT NULL
         ) STRICT;",
    )?;
    Ok(())
}

fn migrate_to_v2(transaction: &Transaction<'_>) -> Result<()> {
    transaction.execute_batch(
        "CREATE INDEX worktrees_project_idx ON worktrees(project_id);
         CREATE INDEX cards_workspace_order_idx ON cards(workspace_id, ordinal);
         CREATE INDEX pending_operations_status_idx
            ON pending_operations(status, created_at_unix_ms);
         CREATE INDEX terminal_recipes_card_idx ON terminal_recipes(card_id);
         CREATE INDEX browser_restore_card_idx ON browser_restore(card_id);",
    )?;
    Ok(())
}

fn migrate_to_v3(transaction: &Transaction<'_>) -> Result<()> {
    // `content_hash` fingerprints everything a card write puts in the database
    // (see `card_content_hash`), which is what lets a flush leave an unchanged
    // card's rows alone instead of rewriting them four times a second. Rows
    // written before this migration hash as NULL, which never matches a
    // computed fingerprint, so an upgraded database simply rewrites each card
    // once and is then in the fast path.
    transaction.execute_batch("ALTER TABLE cards ADD COLUMN content_hash INTEGER;")?;
    Ok(())
}

fn migrate_to_v4(transaction: &Transaction<'_>) -> Result<()> {
    transaction.execute_batch(
        "CREATE TABLE cards_v4 (
            card_id TEXT PRIMARY KEY NOT NULL,
            workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id),
            ordinal INTEGER NOT NULL CHECK (ordinal >= 0),
            generation INTEGER NOT NULL CHECK (generation >= 0),
            title TEXT NOT NULL,
            width_fraction REAL NOT NULL CHECK (width_fraction > 0.0),
            existence_json TEXT NOT NULL,
            kind_tag TEXT NOT NULL CHECK (
                kind_tag IN ('terminal', 'chat', 'browser', 'pull_requests', 'repository')
            ),
            content_json TEXT,
            updated_at_unix_ms INTEGER NOT NULL,
            content_hash INTEGER
         ) STRICT;
         INSERT INTO cards_v4 SELECT * FROM cards;
         DROP TABLE cards;
         ALTER TABLE cards_v4 RENAME TO cards;
         CREATE INDEX cards_workspace_order_idx ON cards(workspace_id, ordinal);",
    )?;
    Ok(())
}

/// Admits the payload-free utility panes: `settings` and `accounts`. Both are
/// admitted by one rebuild so the accounts pane needs no second migration, and
/// a build that knows the kind can always read a database that holds one.
fn migrate_to_v6(transaction: &Transaction<'_>) -> Result<()> {
    transaction.execute_batch(
        "CREATE TABLE cards_v6 (
            card_id TEXT PRIMARY KEY NOT NULL,
            workspace_id TEXT NOT NULL REFERENCES workspaces(workspace_id),
            ordinal INTEGER NOT NULL CHECK (ordinal >= 0),
            generation INTEGER NOT NULL CHECK (generation >= 0),
            title TEXT NOT NULL,
            width_fraction REAL NOT NULL CHECK (width_fraction > 0.0),
            existence_json TEXT NOT NULL,
            kind_tag TEXT NOT NULL CHECK (
                kind_tag IN (
                    'terminal', 'chat', 'browser', 'pull_requests', 'repository',
                    'settings', 'accounts'
                )
            ),
            content_json TEXT,
            updated_at_unix_ms INTEGER NOT NULL,
            content_hash INTEGER
         ) STRICT;
         INSERT INTO cards_v6 SELECT * FROM cards;
         DROP TABLE cards;
         ALTER TABLE cards_v6 RENAME TO cards;
         CREATE INDEX cards_workspace_order_idx ON cards(workspace_id, ordinal);",
    )?;
    Ok(())
}

fn reconcile_startup(connection: &mut Connection, boot_id: &BootId) -> Result<RecoveryReport> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let clean_shutdown = metadata(&transaction, "clean_shutdown")?
        .map(|value| value == "1")
        .unwrap_or(true);
    let prior_boot = metadata(&transaction, "last_boot_id")?;
    let boot_changed = prior_boot
        .as_deref()
        .is_some_and(|prior| prior != boot_id.as_str());
    let dirty_shutdown = !clean_shutdown;

    let operations_requiring_reconciliation = if dirty_shutdown || boot_changed {
        transaction.execute(
            "UPDATE pending_operations
             SET status = 'needs_reconciliation', updated_at_unix_ms = ?1
             WHERE status = 'pending'",
            [now_unix_ms()],
        )?
    } else {
        0
    };

    let mut terminals_downgraded = 0;
    let mut terminals_unreadable = 0;
    if dirty_shutdown || boot_changed {
        let terminal_rows = {
            let mut statement = transaction.prepare(
                "SELECT terminal_id, recipe_json, continuity_json FROM terminal_recipes",
            )?;
            statement
                .query_map([], |row| {
                    Ok((
                        column_bytes(row, 0)?,
                        column_bytes(row, 1)?,
                        column_bytes(row, 2)?,
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, rusqlite::Error>>()?
        };

        for (terminal_id, recipe_json, continuity_json) in terminal_rows {
            // One record that no longer decodes must not stop the store from
            // opening: that would leave the whole window without its
            // workspace, catalog and writer on every launch, since the row
            // stays on disk. It is left exactly as written instead; its card,
            // if one is still open, fails to restore on its own and is
            // reported to the user then.
            let decoded = String::from_utf8(terminal_id.clone())
                .map_err(|error| StoreError::corrupt_row("terminal id", error))
                .and_then(|terminal_id| {
                    Ok((
                        from_json_bytes::<crate::model::LaunchRecipe>(
                            "terminal recipe",
                            &recipe_json,
                        )?,
                        from_json_bytes::<TerminalContinuity>(
                            "terminal continuity",
                            &continuity_json,
                        )?,
                        terminal_id,
                    ))
                });
            let (recipe, continuity, terminal_id) = match decoded {
                Ok(decoded) => decoded,
                Err(error) => {
                    tracing::error!(
                        terminal = %String::from_utf8_lossy(&terminal_id),
                        %error,
                        "terminal record could not be decoded during startup recovery and was left unchanged"
                    );
                    terminals_unreadable += 1;
                    continue;
                }
            };
            let downgraded = match continuity {
                TerminalContinuity::Live {
                    host_session_id,
                    boot_id: recorded_boot,
                    host_incarnation,
                } if !boot_changed => Some(TerminalContinuity::DetachedSameBoot {
                    host_session_id,
                    boot_id: recorded_boot,
                    host_incarnation,
                }),
                TerminalContinuity::Live { .. } | TerminalContinuity::DetachedSameBoot { .. }
                    if boot_changed =>
                {
                    Some(TerminalContinuity::RelaunchAvailable {
                        recipe,
                        last_exit: None,
                    })
                }
                _ => None,
            };
            if let Some(downgraded) = downgraded {
                transaction.execute(
                    "UPDATE terminal_recipes
                     SET continuity_json = ?1, updated_at_unix_ms = ?2
                     WHERE terminal_id = ?3",
                    params![to_json(&downgraded)?, now_unix_ms(), terminal_id],
                )?;
                // The downgrade rewrote a value the owning card's fingerprint
                // covers, so the fingerprint must stop describing the row. Left
                // alone, a reattach that rebuilds the pre-crash `Live`
                // continuity fingerprints identically, the snapshot lane skips
                // the write as unchanged, and the downgraded value nobody
                // agrees with stays in storage permanently.
                transaction.execute(INVALIDATE_CARD_HASH_BY_TERMINAL, [&terminal_id])?;
                terminals_downgraded += 1;
            }
        }
    }

    backfill_prior_terminal_output(&transaction)?;
    set_metadata(&transaction, "clean_shutdown", "0")?;
    set_metadata(&transaction, "last_boot_id", boot_id.as_str())?;
    set_metadata(
        &transaction,
        "last_startup_unix_ms",
        &now_unix_ms().to_string(),
    )?;
    transaction.commit()?;

    Ok(RecoveryReport {
        dirty_shutdown,
        boot_changed,
        operations_requiring_reconciliation,
        terminals_downgraded,
        terminals_unreadable,
    })
}

/// Statements on the save path are spelled out as literals rather than built
/// with `format!`. That keeps every one of them cacheable by SQLite's
/// per-connection statement cache — the save path runs several times a second,
/// so parsing the same SQL over and over was pure overhead — and it keeps table
/// and column names structurally incapable of being interpolated.
const SELECT_WORKSPACE_GENERATION: &str =
    "SELECT generation FROM workspaces WHERE workspace_id = ?1";
const SELECT_WORKSPACE_CARD_GENERATIONS: &str =
    "SELECT card_id, generation FROM cards WHERE workspace_id = ?1";
const SELECT_WORKSPACE_EXISTENCE: &str =
    "SELECT existence_json FROM workspaces WHERE workspace_id = ?1";
const SELECT_PROJECT_GENERATION: &str = "SELECT generation FROM projects WHERE project_id = ?1";
const SELECT_PROJECT_EXISTENCE: &str = "SELECT existence_json FROM projects WHERE project_id = ?1";
const SELECT_WORKTREE_GENERATION: &str = "SELECT generation FROM worktrees WHERE worktree_id = ?1";
const SELECT_TRANSCRIPT_GENERATION: &str =
    "SELECT generation FROM transcript_metadata WHERE terminal_id = ?1";
const SELECT_CARD_WORKSPACE: &str = "SELECT workspace_id FROM cards WHERE card_id = ?1";

const UPSERT_WORKSPACE: &str = "INSERT INTO workspaces (
        workspace_id, generation, schema_version, existence_json, focused_card_id,
        updated_at_unix_ms
     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
     ON CONFLICT(workspace_id) DO UPDATE SET
        generation = excluded.generation,
        schema_version = excluded.schema_version,
        existence_json = excluded.existence_json,
        focused_card_id = excluded.focused_card_id,
        updated_at_unix_ms = excluded.updated_at_unix_ms";

const UPSERT_CARD: &str = "INSERT INTO cards (
        card_id, workspace_id, ordinal, generation, title, width_fraction, existence_json,
        kind_tag, content_json, content_hash, updated_at_unix_ms
     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
     ON CONFLICT(card_id) DO UPDATE SET
        workspace_id = excluded.workspace_id,
        ordinal = excluded.ordinal,
        generation = excluded.generation,
        title = excluded.title,
        width_fraction = excluded.width_fraction,
        existence_json = excluded.existence_json,
        kind_tag = excluded.kind_tag,
        content_json = excluded.content_json,
        content_hash = excluded.content_hash,
        updated_at_unix_ms = excluded.updated_at_unix_ms";

/// Tombstoning rewrites `existence_json` without recomputing the fingerprint,
/// so the fingerprint is cleared: `content_hash` must never describe anything
/// other than the row it sits on.
const TOMBSTONE_CARD: &str = "UPDATE cards
     SET generation = ?1, existence_json = ?2, content_hash = NULL, updated_at_unix_ms = ?3
     WHERE card_id = ?4";

/// Clearing `cards.content_hash` is how a write that bypasses the snapshot lane
/// keeps the fingerprint's contract: it must never describe anything other than
/// the row it sits on. A cleared fingerprint matches no computed one, so the
/// next snapshot takes the full write path instead of skipping it.
const INVALIDATE_CARD_HASH: &str = "UPDATE cards SET content_hash = NULL WHERE card_id = ?1";

/// The same clear, for writers that reach a card through the terminal it owns.
const INVALIDATE_CARD_HASH_BY_TERMINAL: &str = "UPDATE cards SET content_hash = NULL
     WHERE card_id = (SELECT card_id FROM terminal_recipes WHERE terminal_id = ?1)";

const UPSERT_TERMINAL_RECIPE: &str = "INSERT INTO terminal_recipes (
        terminal_id, card_id, generation, recipe_json, continuity_json, resume_hint,
        updated_at_unix_ms, recovery_origin, owned_codex_listener, predecessor
     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
     ON CONFLICT(terminal_id) DO UPDATE SET
        card_id = excluded.card_id,
        generation = excluded.generation,
        recipe_json = excluded.recipe_json,
        continuity_json = excluded.continuity_json,
        resume_hint = excluded.resume_hint,
        updated_at_unix_ms = excluded.updated_at_unix_ms,
        recovery_origin = excluded.recovery_origin,
        owned_codex_listener = excluded.owned_codex_listener,
        predecessor = excluded.predecessor";

const UPSERT_TRANSCRIPT_PATH: &str = "INSERT INTO transcript_metadata (
        terminal_id, generation, path_json, byte_len, durable_offset, updated_at_unix_ms
     ) VALUES (?1, ?2, ?3, 0, 0, ?4)
     ON CONFLICT(terminal_id) DO UPDATE SET
        path_json = excluded.path_json,
        updated_at_unix_ms = excluded.updated_at_unix_ms";

const UPSERT_BROWSER_RESTORE: &str = "INSERT INTO browser_restore (
        browser_id, card_id, generation, current_url, history_json, history_index,
        scroll_x, scroll_y, fidelity, updated_at_unix_ms
     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
     ON CONFLICT(browser_id) DO UPDATE SET
        card_id = excluded.card_id,
        generation = excluded.generation,
        current_url = excluded.current_url,
        history_json = excluded.history_json,
        history_index = excluded.history_index,
        scroll_x = excluded.scroll_x,
        scroll_y = excluded.scroll_y,
        fidelity = excluded.fidelity,
        updated_at_unix_ms = excluded.updated_at_unix_ms";

/// A payload table whose primary identity a card owns for life.
struct PayloadIdentity {
    /// Refuses a payload identity another card already owns, given the
    /// identity and that card.
    claimed: fn(&str, &str) -> StoreError,
    /// Refuses a card's replacement of its stable identity, given the card,
    /// the identity it owns and the one it offered.
    replaced: fn(&str, &str, &str) -> StoreError,
    card_by_payload: &'static str,
    payload_by_card: &'static str,
}

const TERMINAL_PAYLOAD_IDENTITY: PayloadIdentity = PayloadIdentity {
    claimed: |payload, card| invalid_state!("terminal_id {payload} already belongs to card {card}"),
    replaced: |card, stable, payload| {
        invalid_state!("card {card} cannot replace stable terminal_id {stable} with {payload}")
    },
    card_by_payload: "SELECT card_id FROM terminal_recipes WHERE terminal_id = ?1",
    payload_by_card: "SELECT terminal_id FROM terminal_recipes WHERE card_id = ?1",
};

const BROWSER_PAYLOAD_IDENTITY: PayloadIdentity = PayloadIdentity {
    claimed: |payload, card| invalid_state!("browser_id {payload} already belongs to card {card}"),
    replaced: |card, stable, payload| {
        invalid_state!("card {card} cannot replace stable browser_id {stable} with {payload}")
    },
    card_by_payload: "SELECT card_id FROM browser_restore WHERE browser_id = ?1",
    payload_by_card: "SELECT browser_id FROM browser_restore WHERE card_id = ?1",
};

/// `isolate_refused_cards` lets the window commit around an open card whose
/// content storage refuses, as [`save_open_card`] describes; without it, such
/// a card refuses the whole snapshot.
fn save_workspace_transaction(
    transaction: &Transaction<'_>,
    state: &WorkspaceState,
    base: SnapshotBase<'_>,
    offered_cards: &mut OfferedCards,
    isolate_refused_cards: bool,
    prior_changes: bool,
    handoffs: &HashMap<CardId, TerminalId>,
) -> Result<WorkspaceCommit> {
    validate_workspace(state)?;
    let workspace_id = state.id.to_string();
    let stored = transaction
        .prepare_cached(
            "SELECT generation, schema_version, existence_json, focused_card_id
             FROM workspaces WHERE workspace_id = ?1",
        )?
        .query_row([&workspace_id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })
        .optional()?;
    let actual = stored
        .as_ref()
        .map(|(generation, ..)| i64_to_u64(*generation, "stored generation"))
        .transpose()?;
    check_generation("workspace", state.id, base.workspace, actual)?;
    let stored_existence = stored
        .as_ref()
        .map(|(_, _, existence, _)| from_json("entity existence", existence))
        .transpose()?;
    let existence_changed = stored_existence.as_ref() != Some(&state.existence);
    reject_tombstone_resurrection(stored_existence, &state.existence, || {
        invalid_state!("tombstoned workspace {} cannot be resurrected", state.id)
    })?;
    let timestamp = now_unix_ms();
    let schema_version = i64::from(state.schema_version);
    let mut focused = state.focused.map(|id| id.to_string());
    let write_workspace = |focused: Option<&str>| -> Result<u64> {
        let generation = next_generation(base.workspace, "workspace", state.id)?;
        transaction
            .prepare_cached(UPSERT_WORKSPACE)?
            .execute(params![
                workspace_id,
                u64_to_i64(generation, "workspace generation")?,
                schema_version,
                to_json(&state.existence)?,
                focused,
                timestamp,
            ])?;
        Ok(generation)
    };
    // Cards need a parent row on their first save. Existing workspaces can
    // wait until the snapshot has settled to know whether anything changed.
    let inserted = if stored.is_none() {
        Some(write_workspace(focused.as_deref())?)
    } else {
        None
    };
    let before_navigation = transaction.total_changes();
    set_metadata(
        transaction,
        &format!("workspace:{workspace_id}:navigation:active_worktree"),
        &to_json(&state.active_worktree)?,
    )?;
    set_metadata(
        transaction,
        &format!("workspace:{workspace_id}:navigation:worktree_focus"),
        &ordered_map_json(&state.worktree_focus)?,
    )?;
    set_metadata(
        transaction,
        &format!("workspace:{workspace_id}:navigation:project_order"),
        &to_json(&state.project_order)?,
    )?;
    set_metadata(
        transaction,
        &format!("workspace:{workspace_id}:navigation:{CHANNELS_FIELD}"),
        &to_json(&state.channels)?,
    )?;
    set_metadata(
        transaction,
        &format!("workspace:{workspace_id}:navigation:{ACTIVE_CHANNEL_FIELD}"),
        &to_json(&state.active_channel)?,
    )?;
    set_metadata(
        transaction,
        &format!("workspace:{workspace_id}:navigation:card_scopes"),
        &ordered_map_json(&state.card_scopes)?,
    )?;
    set_metadata(
        transaction,
        &format!("workspace:{workspace_id}:navigation:workspace_history"),
        &to_json(&state.workspace_history)?,
    )?;
    // Written by one release only; nothing reads it any more.
    transaction
        .prepare_cached("DELETE FROM metadata WHERE key = ?1")?
        .execute([format!(
            "workspace:{workspace_id}:navigation:workspace_visits"
        )])?;
    set_metadata(
        transaction,
        &format!("workspace:{workspace_id}:navigation:agent_updates"),
        &to_json(&state.agent_updates)?,
    )?;
    set_metadata(
        transaction,
        &format!("workspace:{workspace_id}:navigation:chat_drafts"),
        &ordered_map_json(&state.chat_drafts)?,
    )?;
    set_metadata(
        transaction,
        &format!("workspace:{workspace_id}:navigation:chat_draft_attachments"),
        &ordered_map_json(&state.chat_draft_attachments)?,
    )?;
    set_metadata(
        transaction,
        &format!("workspace:{workspace_id}:navigation:chat_draft_deliveries"),
        &ordered_map_json(&state.chat_draft_deliveries)?,
    )?;
    // Only an open chat can come back to show what its provider held.
    let open_chats = open_chat_sessions(&state.cards);
    let models = state
        .chat_draft_models
        .iter()
        .filter(|(id, model)| {
            open_chats
                .get(id)
                .is_some_and(|session| model.applies_to(session))
        })
        .map(|(id, model)| (*id, model.clone()))
        .collect::<HashMap<_, _>>();
    set_metadata(
        transaction,
        &format!("workspace:{workspace_id}:navigation:chat_draft_models"),
        &ordered_map_json(&models)?,
    )?;
    let waiting = state
        .chat_waiting_messages
        .iter()
        .filter_map(|(id, queue)| {
            let source = open_chats.get(id)?;
            let mut queue = queue.clone();
            queue.messages.truncate(crate::chat::QueuedMessage::LIMIT);
            queue.restored = queue.restored.filter(|receipt| receipt.source == source.id);
            (!queue.is_empty()).then_some((*id, queue))
        })
        .collect::<HashMap<_, _>>();
    set_metadata(
        transaction,
        &format!("workspace:{workspace_id}:navigation:chat_waiting_messages"),
        &ordered_map_json(&waiting)?,
    )?;
    let update_held = state
        .chat_update_held
        .iter()
        .filter(|(id, held)| open_chats.contains_key(*id) && !held.is_empty())
        .map(|(id, held)| (*id, held.clone()))
        .collect::<HashMap<_, _>>();
    set_metadata(
        transaction,
        &format!("workspace:{workspace_id}:navigation:chat_update_held"),
        &ordered_map_json(&update_held)?,
    )?;
    let mut kept_drafts = state
        .kept_chat_drafts
        .iter()
        .filter(|(id, draft)| !open_chats.contains_key(id) || draft.keeps_queue_at_origin())
        .map(|(id, draft)| (*id, draft.clone()))
        .collect::<HashMap<_, _>>();
    crate::model::KeptChatDraft::retain_recent(&mut kept_drafts, timestamp);
    set_metadata(
        transaction,
        &format!("workspace:{workspace_id}:navigation:kept_chat_drafts"),
        &ordered_map_json(&kept_drafts)?,
    )?;
    set_metadata(
        transaction,
        &format!("workspace:{workspace_id}:navigation:stopping_chats"),
        &to_json(&state.stopping_chats)?,
    )?;
    set_metadata(
        transaction,
        &format!("workspace:{workspace_id}:navigation:pending_chat_close_acknowledgements"),
        &to_json(&state.pending_chat_close_acknowledgements)?,
    )?;
    set_metadata(
        transaction,
        &format!("workspace:{workspace_id}:navigation:pending_chat_pane_removals"),
        &ordered_map_json(&state.pending_chat_pane_removals)?,
    )?;
    set_metadata(
        transaction,
        &format!("workspace:{workspace_id}:navigation:pending_pane_closes"),
        &ordered_map_json(&state.pending_pane_closes)?,
    )?;
    set_metadata(
        transaction,
        &format!("workspace:{workspace_id}:navigation:repository_navigation"),
        &ordered_map_json(&state.repository_navigation)?,
    )?;
    set_metadata(
        transaction,
        &format!("workspace:{workspace_id}:navigation:workspace_model_identity"),
        &to_json(&state.workspace_model_identity)?,
    )?;

    let pending = state
        .pending_chat_admissions
        .iter()
        .filter(|(id, source)| open_chats.get(*id) == Some(source))
        // Ordered, so an unchanged set serializes to the bytes already stored.
        .collect::<BTreeMap<_, _>>();
    set_metadata(
        transaction,
        &format!("workspace:{workspace_id}:navigation:pending_chat_admissions"),
        &to_json(&pending)?,
    )?;
    set_metadata(
        transaction,
        &format!("workspace:{workspace_id}:navigation:local_only_cards"),
        &ordered_set_json(&state.local_only_cards)?,
    )?;
    set_metadata(
        transaction,
        &format!("workspace:{workspace_id}:navigation:pending_terminal_creations"),
        &ordered_set_json(&state.pending_terminal_creations)?,
    )?;
    let mut changed = prior_changes || before_navigation != transaction.total_changes();

    let existing = existing_cards(transaction, &workspace_id)?;
    let incoming_ids = state
        .cards
        .iter()
        .map(|card| card.id)
        .collect::<BTreeSet<_>>();
    let mut card_generations = BTreeMap::new();
    let mut refused = Vec::new();

    for (ordinal, card) in state.cards.iter().enumerate() {
        let expected = base.cards.get(&card.id).copied().unwrap_or(0);
        let unreadable;
        let mut stored = existing.get(&card.id);
        if let Some(row) = stored {
            let failed_restore = row.existence.is_open()
                && offered_cards
                    .unrestored
                    .get(&card.id)
                    .is_some_and(|unrestored| unrestored.holds(state.id, row));
            // Retry the legacy row only for an open projection or an explicit
            // close of that projection before its first save.
            let repairs_absence = row.snapshot_absence
                && (card.existence.is_open() || is_explicit_close(&card.existence))
                && snapshot_payload_is_unreadable(transaction, card.id, row)
                    .map_err(|error| error.in_card(card.id))?;
            if failed_restore || repairs_absence {
                unreadable = ExistingCard {
                    unreadable: true,
                    verified_handoff_source: handoffs.get(&card.id).copied(),
                    ..*row
                };
                stored = Some(&unreadable);
            }
        }
        let generation = if card.existence.is_open() {
            save_open_card(
                transaction,
                (state.id, &workspace_id),
                ordinal,
                card,
                expected,
                stored,
                timestamp,
                isolate_refused_cards.then_some(&mut refused),
                &mut offered_cards.settled,
            )
        } else {
            save_closed_card(
                transaction,
                (state.id, &workspace_id),
                ordinal,
                card,
                expected,
                stored,
                timestamp,
                offered_cards,
            )
        }
        .map_err(|error| error.in_card(card.id))?;
        // SQLite's total_changes includes writes rolled back to a savepoint.
        // The settled generation describes what the snapshot will commit.
        changed |= generation != stored.map_or(0, |row| row.generation);
        card_generations.insert(card.id, generation);
    }
    // A refused card keeps what storage holds for it, which may be its
    // tombstone, and the window cannot be stored focusing a closed card.
    if let Some(id) = state.focused
        && refused
            .iter()
            .any(|error| matches!(error, StoreError::Card { card, .. } if *card == id))
        && existing
            .get(&id)
            .is_some_and(|stored| !stored.existence.is_open())
    {
        focused = None;
    }

    for (card_id, stored) in &existing {
        if incoming_ids.contains(card_id) {
            continue;
        }
        // A card the window could not restore was never in its snapshot to
        // leave out, so its absence closes nothing. It keeps its row, open and
        // unchanged, for a later offer of the card to replace.
        if offered_cards
            .unrestored
            .get(card_id)
            .is_some_and(|unrestored| unrestored.holds(state.id, stored))
        {
            card_generations.insert(*card_id, stored.generation);
            continue;
        }
        let tombstone = Existence::Closed {
            tombstone: Tombstone {
                operation_id: None,
                closed_at_unix_ms: timestamp,
                reason: Some(SNAPSHOT_ABSENCE_REASON.into()),
            },
        };
        let generation = tombstone_card(transaction, *card_id, stored, &tombstone, timestamp)?;
        changed |= generation != stored.generation;
        card_generations.insert(*card_id, generation);
    }
    // A final receipt can be suppressed only after its destination can be
    // recovered from this same commit. In particular, a separately refused
    // card or a not-yet-saved reopen placeholder cannot consume the queue.
    if !state.returned_chat_queues.is_empty() {
        let mut checkpoint = transaction.prepare_cached(
            "INSERT INTO returned_chat_queues (origin_card_id, source_terminal_id, queue_fingerprint)
             SELECT card_id, ?2, ?3 FROM cards
             WHERE card_id = ?1 AND kind_tag = 'chat'
                AND CASE WHEN json_valid(content_json) THEN json_extract(content_json, '$.id')
                    END = ?2
             ON CONFLICT(origin_card_id, source_terminal_id, queue_fingerprint) DO NOTHING",
        )?;
        for (origin, sources) in &state.returned_chat_queues {
            for ((source, fingerprint), recipient) in sources {
                let Some(recipient) = recipient else {
                    continue;
                };
                if open_chats.contains_key(recipient)
                    && !refused.iter().any(
                        |error| matches!(error, StoreError::Card { card, .. } if card == recipient),
                    )
                    && (state.chat_drafts.contains_key(recipient)
                        || state.chat_draft_attachments.contains_key(recipient)
                        || waiting
                            .get(recipient)
                            .is_some_and(|queue| !queue.messages.is_empty()))
                {
                    changed |= checkpoint.execute(params![
                        origin.to_string(),
                        source.to_string(),
                        fingerprint.as_slice()
                    ])? != 0;
                }
            }
        }
    }
    // A card this workspace no longer offers has nothing left to skip,
    // whether its row was tombstoned above, never stored or has moved on.
    // What this connection remembers for a workspace is bounded by the
    // snapshot it saved last for it; other workspaces keep theirs.
    let offered = |workspace: WorkspaceId, card: &CardId| {
        workspace != state.id || incoming_ids.contains(card)
    };
    offered_cards
        .settled
        .retain(|card, settled| offered(settled.workspace, card));
    offered_cards
        .refused
        .retain(|card, refused| offered(refused.workspace, card));
    // A row written since it was found undecodable, by this snapshot or an
    // earlier one, carries a later generation and is an ordinary card now.
    // Whether this transaction commits does not matter: the generation read
    // here was committed before it began.
    offered_cards.unrestored.retain(|card, unrestored| {
        unrestored.workspace != state.id
            || existing
                .get(card)
                .is_some_and(|stored| unrestored.holds(state.id, stored))
    });

    let generation = if let Some(inserted) = inserted {
        inserted
    } else if changed
        || existence_changed
        || stored.is_some_and(|(_, schema, _, saved_focus)| {
            schema != schema_version || saved_focus != focused
        })
    {
        write_workspace(focused.as_deref())?
    } else {
        base.workspace
    };
    Ok(WorkspaceCommit {
        generation,
        card_generations,
        refused,
    })
}

/// Runs a savepoint statement. Every card of every flush passes through one,
/// so the statement is prepared once per connection rather than parsed anew.
fn savepoint(transaction: &Transaction<'_>, statement: &str) -> Result<()> {
    transaction.prepare_cached(statement)?.execute([])?;
    Ok(())
}

/// The conversation each open chat card holds, by card.
fn open_chat_sessions(cards: &Cards) -> HashMap<CardId, &crate::chat::Session> {
    cards
        .iter()
        .filter(|card| card.existence.is_open())
        .filter_map(|card| match &card.kind {
            CardKind::Chat(session) => Some((card.id, session)),
            _ => None,
        })
        .collect()
}

/// Writes a card the snapshot holds open.
///
/// A card offered as this connection last settled it, over the row that
/// settlement left, is what [`save_card`] would find unchanged, and is passed
/// over without serializing it again; see [`SettledCard`]. Anything else is
/// written, and what storage then holds is remembered in `settled`.
///
/// Storage refuses content that would break what a stored card promises - a
/// conversation re-pointed without its replacement, a conversion it cannot
/// make. Each snapshot is the whole window, so refusing it for one such card
/// would leave every other pane's changes unsaved for as long as that card
/// stays as it is. With `refused`, a card storage already holds instead keeps
/// exactly what is stored for it, generation included, and the rest of the
/// window commits. The refusal is returned in `refused` so the writer goes on
/// reporting the card until a later snapshot saves it or closes it. Without
/// it, the refusal refuses the snapshot.
///
/// Only content is isolated this way. A stale base still fails the snapshot,
/// which the writer rebases, and a card storage has never held has nothing to
/// keep, so its refusal still refuses the window. A card kept this way also
/// keeps the terminal or browser it holds, so a later card in the same
/// snapshot that takes that identity over is refused in turn.
#[allow(clippy::too_many_arguments)]
fn save_open_card(
    transaction: &Transaction<'_>,
    (workspace, workspace_id): (WorkspaceId, &str),
    ordinal: usize,
    card: &CardState,
    expected: u64,
    stored: Option<&ExistingCard>,
    timestamp: i64,
    refused: Option<&mut Vec<StoreError>>,
    settled: &mut HashMap<CardId, SettledCard>,
) -> Result<u64> {
    if let Some(stored) = stored
        && settled
            .get(&card.id)
            .is_some_and(|settled| settled.holds(workspace, ordinal, card, expected, stored))
    {
        return Ok(expected);
    }
    let write = |stored: Option<&ExistingCard>| {
        save_card(
            transaction,
            workspace_id,
            ordinal,
            card,
            expected,
            stored,
            timestamp,
        )
    };
    let saved = match (stored, refused) {
        (Some(stored), Some(refused)) => {
            savepoint(transaction, "SAVEPOINT open_card")?;
            match write(Some(stored)) {
                Err(error) if error.refuses_content() => {
                    savepoint(transaction, "ROLLBACK TO open_card")?;
                    savepoint(transaction, "RELEASE open_card")?;
                    refused.push(error.in_card(card.id));
                    return Ok(stored.generation);
                }
                written => {
                    savepoint(transaction, "RELEASE open_card")?;
                    written?
                }
            }
        }
        (stored, _) => write(stored)?,
    };
    // Recorded before the transaction commits, which is sound for the reason
    // `SettledCard` gives: it is trusted only while the row carries the
    // fingerprint written here.
    settled.insert(
        card.id,
        SettledCard {
            workspace,
            ordinal,
            card: card.clone(),
            content_hash: saved.content_hash,
        },
    );
    Ok(saved.generation)
}

/// A card row as [`save_card`] left it.
struct SavedCard {
    generation: u64,
    /// The fingerprint the row carries, which describes the card just offered.
    content_hash: i64,
}

/// Writes one card of a workspace snapshot, returning what storage holds for it
/// afterwards.
fn save_card(
    transaction: &Transaction<'_>,
    workspace_id: &str,
    ordinal: usize,
    card: &CardState,
    expected: u64,
    stored: Option<&ExistingCard>,
    timestamp: i64,
) -> Result<SavedCard> {
    let kind = card_kind(&card.kind);
    let card_id = card.id.to_string();

    if stored.is_none() {
        // Only a card this workspace has never owned can collide with a row
        // belonging to another workspace; every stored card is ours by
        // construction, which keeps this lookup off the steady-state path
        // entirely.
        if let Some(other) = transaction
            .prepare_cached(SELECT_CARD_WORKSPACE)?
            .query_row([&card_id], |row| row.get::<_, String>(0))
            .optional()?
            && other != workspace_id
        {
            return Err(invalid_state!(
                "card {card_id} already belongs to workspace {other}"
            ));
        }
    }

    if let Some(stored) = stored {
        if stored.existence == StoredExistence::Closed
            && !matches!(card.existence, Existence::Closed { .. })
            && !(card.existence.is_open() && stored.snapshot_absence && stored.unreadable)
        {
            return Err(StoreError::InvalidState(Violation::new(
                CARD_RESURRECTION,
                format!("tombstoned card {card_id} cannot be resurrected"),
            )));
        }
        if expected != stored.generation {
            return Err(StoreError::StaleGeneration {
                entity: format!("card {card_id}"),
                expected,
                actual: stored.generation,
            });
        }
        if stored.kind != kind {
            validate_card_conversion(transaction, card, stored)?;
        }
    } else if expected != 0 {
        return Err(StoreError::StaleGeneration {
            entity: format!("new card {card_id}"),
            expected,
            actual: 0,
        });
    }
    let write = CardWrite::build(workspace_id, &card_id, ordinal, card, kind)?;
    // Every value this write would bind, apart from `generation` and
    // `updated_at_unix_ms`, is already stored byte for byte. Both of those
    // columns describe the last *content* change, so leaving the rows untouched
    // is not an approximation of the write — it is the write, with zero dirtied
    // pages and zero WAL frames.
    let unchanged = stored.is_some_and(|stored| {
        !stored.unreadable && stored.content_hash == Some(write.content_hash)
    });
    if let CardKind::Chat(session) = &card.kind {
        // A conversation offered exactly as stored cannot have changed its
        // identity, so only a changed one is compared with the stored row.
        validate_chat_identity(transaction, card.id, session, stored.filter(|_| !unchanged))?;
    }
    if unchanged {
        return Ok(SavedCard {
            generation: expected,
            content_hash: write.content_hash,
        });
    }
    if stored.is_some_and(|stored| stored.unreadable) {
        // The record restore could not decode is about to be replaced, which
        // the restore warning promised to keep until now; say so for every
        // kind of card, whether or not any check was skipped on the way.
        tracing::warn!(
            card = %card.id,
            kind = kind.as_str(),
            stored_generation = expected,
            "replacing a card record that could not be restored with the copy offered for it"
        );
    }

    let card_generation = next_generation(expected, "card", card.id)?;
    transaction.prepare_cached(UPSERT_CARD)?.execute(params![
        card_id,
        workspace_id,
        write.ordinal,
        u64_to_i64(card_generation, "card generation")?,
        card.title,
        f64::from(card.width_fraction),
        write.existence_json,
        kind.as_str(),
        write.content_json,
        write.content_hash,
        timestamp,
    ])?;
    save_card_payload(transaction, &card_id, &write, card_generation, timestamp)?;
    Ok(SavedCard {
        generation: card_generation,
        content_hash: write.content_hash,
    })
}

/// Writes a card the snapshot holds closed.
///
/// A closed card is final, but its content still matters: restore reads which
/// terminal it claims, so a hosted terminal it ran is never adopted as a new
/// card. It is written in full when storage accepts that. When storage refuses
/// the content instead - a conversion, a rebound identity - the tombstone
/// alone is stored over what storage holds: a card the user closed must never
/// keep the rest of the window from saving, and closing is the remedy offered
/// for exactly that refusal.
///
/// The window goes on offering the card in every later snapshot, so how each
/// offer was settled is remembered in `offered_cards`. The same content offered
/// over the row it settled is neither written, nor serialized to be compared,
/// nor, when it was refused, reported a second time.
#[allow(clippy::too_many_arguments)]
fn save_closed_card(
    transaction: &Transaction<'_>,
    (workspace, workspace_id): (WorkspaceId, &str),
    ordinal: usize,
    card: &CardState,
    expected: u64,
    stored: Option<&ExistingCard>,
    timestamp: i64,
    offered_cards: &mut OfferedCards,
) -> Result<u64> {
    if let Some(stored) = stored
        && offered_cards
            .settled
            .get(&card.id)
            .is_some_and(|settled| settled.holds(workspace, ordinal, card, expected, stored))
    {
        // What a write that found its fingerprint stored would have done, as
        // the acceptance it is.
        offered_cards.refused.remove(&card.id);
        return Ok(expected);
    }
    if let Some(stored) = stored
        && stored.kind == PersistedCardKind::Terminal
        && stored.has_content
    {
        if expected != stored.generation {
            return Err(StoreError::StaleGeneration {
                entity: format!("card {}", card.id),
                expected,
                actual: stored.generation,
            });
        }
        // This tombstone's terminal is now owned by another open card. Keep
        // its archived historical descriptor; a stale snapshot must never
        // reclaim that live identity or erase the archive.
        return tombstone_card(transaction, card.id, stored, &card.existence, timestamp);
    }
    if let Some(refused) = offered_cards.refused.get(&card.id)
        && refused.repeats(workspace, card, stored)
    {
        return Ok(refused.generation);
    }
    savepoint(transaction, "SAVEPOINT closed_card")?;
    let written = save_card(
        transaction,
        workspace_id,
        ordinal,
        card,
        expected,
        stored,
        timestamp,
    );
    match written {
        Err(error) if error.refuses_content() => {
            savepoint(transaction, "ROLLBACK TO closed_card")?;
            savepoint(transaction, "RELEASE closed_card")?;
            tracing::warn!(
                card = %card.id,
                %error,
                "storage refused a closed card's final content; storing its tombstone alone"
            );
            let generation = match stored {
                Some(stored)
                    if stored.snapshot_absence
                        && stored.unreadable
                        && is_explicit_close(&card.existence) =>
                {
                    // The user closed the projection before it could repair
                    // this row. A later offer must respect that close.
                    write_card_tombstone(transaction, card.id, stored, &card.existence, timestamp)?
                }
                Some(stored) => {
                    tombstone_card(transaction, card.id, stored, &card.existence, timestamp)?
                }
                // Storage never held the card, so there is nothing to close.
                None => 0,
            };
            // Recorded before the transaction commits, which is sound: a
            // rollback leaves the row at an earlier generation or still open,
            // and neither matches what is remembered here.
            offered_cards.refused.insert(
                card.id,
                RefusedClosure {
                    workspace,
                    offered: card.clone(),
                    generation,
                },
            );
            Ok(generation)
        }
        written => {
            savepoint(transaction, "RELEASE closed_card")?;
            let saved = written?;
            offered_cards.refused.remove(&card.id);
            // Recorded before the transaction commits, which is sound for the
            // reason `SettledCard` gives: it is trusted only while the row
            // carries the fingerprint written here.
            offered_cards.settled.insert(
                card.id,
                SettledCard {
                    workspace,
                    ordinal,
                    card: card.clone(),
                    content_hash: saved.content_hash,
                },
            );
            Ok(saved.generation)
        }
    }
}

const SNAPSHOT_ABSENCE_REASON: &str = "absent from a newer workspace snapshot";

/// Whether a window snapshot omitted this card without a close operation.
pub fn is_snapshot_absence(existence: &Existence) -> bool {
    matches!(
        existence,
        Existence::Closed { tombstone }
            if tombstone.operation_id.is_none()
                && tombstone.reason.as_deref() == Some(SNAPSHOT_ABSENCE_REASON)
    )
}

fn is_explicit_close(existence: &Existence) -> bool {
    matches!(existence, Existence::Closed { .. }) && !is_snapshot_absence(existence)
}

/// Before restore failures were tracked per card, a save mistook an omitted
/// unreadable row for a close. Confirm the payload failure in the transaction
/// accepting an offer over that exact legacy row.
fn snapshot_payload_is_unreadable(
    transaction: &Transaction<'_>,
    card: CardId,
    stored: &ExistingCard,
) -> Result<bool> {
    // An archived terminal has already transferred its resource ownership.
    if stored.kind == PersistedCardKind::Terminal && stored.has_content {
        return Ok(false);
    }
    let content = transaction
        .prepare_cached("SELECT content_json FROM cards WHERE card_id = ?1")?
        .query_row(
            [card.to_string()],
            |row| Ok(row.get::<_, Option<String>>(0)),
        )?;
    let decoded = content.map_err(StoreError::from).and_then(|content| {
        load_card_kind(transaction, card, stored.kind, false, content.as_deref())
    });
    match decoded {
        Err(StoreError::CorruptRow { .. } | StoreError::InvalidUuid { .. })
        | Err(StoreError::Sqlite(rusqlite::Error::FromSqlConversionFailure(..))) => Ok(true),
        Ok(_) => Ok(false),
        Err(error) => Err(error),
    }
}

/// Stores `tombstone` over the card row storage holds, leaving its content,
/// and returns the card's generation afterwards. A card storage already holds
/// closed stays as it is.
fn tombstone_card(
    transaction: &Transaction<'_>,
    card: CardId,
    stored: &ExistingCard,
    tombstone: &Existence,
    timestamp: i64,
) -> Result<u64> {
    if !stored.existence.is_open() {
        return Ok(stored.generation);
    }
    write_card_tombstone(transaction, card, stored, tombstone, timestamp)
}

fn write_card_tombstone(
    transaction: &Transaction<'_>,
    card: CardId,
    stored: &ExistingCard,
    tombstone: &Existence,
    timestamp: i64,
) -> Result<u64> {
    let generation = next_generation(stored.generation, "card", card)?;
    transaction
        .prepare_cached(TOMBSTONE_CARD)?
        .execute(params![
            u64_to_i64(generation, "card generation")?,
            to_json(tombstone)?,
            timestamp,
            card.to_string(),
        ])?;
    Ok(generation)
}

/// Kind changes are restricted to an exact conversation handoff, within the
/// same workspace/card CAS transaction as the following payload write.
fn validate_card_conversion(
    transaction: &Transaction<'_>,
    card: &CardState,
    previous: &ExistingCard,
) -> Result<()> {
    let invalid = || invalid_state!("card {} has an invalid chat/terminal conversion", card.id);
    match (previous.kind, &card.kind) {
        (PersistedCardKind::Terminal, CardKind::Chat(session)) => {
            let source = session.terminal.as_deref();
            if source.is_some_and(|source| {
                source.id != session.id
                    || !(source_chat_launch_matches(source, session)
                        || codex_cli_view(session, source))
            }) || exact_chat_resume(session).is_none()
            {
                return Err(invalid());
            }
            // The conversation must have started from the terminal stored
            // for the card.
            let stored = transaction
                .query_row(
                    "SELECT terminal_id, recipe_json, continuity_json FROM terminal_recipes WHERE card_id = ?1",
                    [card.id.to_string()],
                    |row| Ok((column_bytes(row, 0)?, column_bytes(row, 1)?, column_bytes(row, 2)?)),
                )
                .optional()?;
            let Some((id, recipe, continuity)) = stored else {
                // A terminal card restores from its recipe, so one that could
                // not be restored may have none left to compare.
                return if previous.unreadable && source.is_some() {
                    Ok(())
                } else {
                    Err(rusqlite::Error::QueryReturnedNoRows.into())
                };
            };
            if id != session.id.to_string().as_bytes() {
                return Err(invalid());
            }
            let recipe = checked_content::<crate::model::LaunchRecipe>(
                card.id,
                "terminal recipe",
                &recipe,
                previous,
            )?;
            if let Some(source) = source {
                if recipe.is_some_and(|recipe| recipe != source.launch) {
                    return Err(invalid());
                }
            } else {
                let continuity =
                    checked_content(card.id, "terminal continuity", &continuity, previous)?;
                if !recipe.zip(continuity).is_some_and(|(recipe, continuity)| {
                    retained_claude_replaces_terminal(session, &recipe, &continuity)
                }) {
                    return Err(invalid());
                }
            }
        }
        (PersistedCardKind::Chat, CardKind::Terminal(terminal)) => {
            let content = stored_chat_content(transaction, card.id)?;
            // Restore can reject a decoded chat's native continuity too.
            let Some(session) =
                checked_content::<crate::chat::Session>(card.id, "chat card", &content, previous)?
                    .filter(|session| {
                        previous.verified_handoff_source.is_none()
                            || session.has_valid_native_continuity()
                    })
            else {
                return recover_unreadable_chat_handoff(
                    transaction,
                    card.id,
                    &content,
                    terminal,
                    previous.verified_handoff_source,
                );
            };
            let proof = terminal.continuity.live_proof();
            let reattach = session.launch.provider == crate::agent::Provider::Codex
                && proof.is_some()
                && match &session.terminal {
                    Some(source) => {
                        terminal.id == source.id
                            && terminal.launch == source.launch
                            && proof == source.continuity.live_proof()
                    }
                    None => codex_cli_view(&session, terminal),
                };
            if !reattach
                && (terminal.id == session.id
                    || !session.launch.resumes_in_terminal(&terminal.launch))
            {
                return Err(invalid());
            }
            if session
                .terminal
                .as_ref()
                .is_some_and(|source| source.transcript_path != terminal.transcript_path)
            {
                return Err(invalid());
            }
            if terminal.id != session.id {
                rekey_terminal_handoff(transaction, card.id, session.id, terminal.id)?;
            }
        }
        _ => return Err(invalid()),
    }
    Ok(())
}

/// These fields can still be readable when another field in the saved chat
/// uses an unknown variant.
#[derive(serde::Deserialize)]
struct ChatHandoffSource {
    id: TerminalId,
    launch: crate::chat::Launch,
    terminal: ChatHandoffTerminal,
}

#[derive(serde::Deserialize)]
struct ChatHandoffTerminal {
    id: TerminalId,
    #[serde(deserialize_with = "serde::Deserialize::deserialize")]
    transcript_path: Option<PathBuf>,
}

impl ChatHandoffSource {
    fn decode(content: &[u8]) -> Option<Self> {
        let source: Self = serde_json::from_slice(content).ok()?;
        source.launch.session_id.as_ref()?;
        Some(source)
    }
}

fn recover_unreadable_chat_handoff(
    transaction: &Transaction<'_>,
    card: CardId,
    content: &[u8],
    terminal: &TerminalSession,
    verified_source: Option<TerminalId>,
) -> Result<()> {
    let source = match ChatHandoffSource::decode(content) {
        Some(source) => {
            if source.id != source.terminal.id
                || source.terminal.transcript_path != terminal.transcript_path
                || !source.launch.resumes_in_terminal(&terminal.launch)
            {
                return Ok(());
            }
            Some(source.id)
        }
        None => verified_source,
    };
    let Some(source) = source.filter(|source| *source != terminal.id) else {
        return Ok(());
    };
    // Recheck the exact owner and transcript path under the same transaction
    // as the card save, even when the host confirmed the handoff.
    let path = transaction
        .query_row(
            "SELECT m.path_json FROM terminal_recipes r
             LEFT JOIN transcript_metadata m ON m.terminal_id = r.terminal_id
             WHERE r.card_id = ?1 AND r.terminal_id = ?2",
            params![card.to_string(), source.to_string()],
            |row| match row.get_ref(0)? {
                rusqlite::types::ValueRef::Null => Ok(None),
                _ => column_bytes(row, 0).map(Some),
            },
        )
        .optional()?;
    let Some(path) = path else {
        return Ok(());
    };
    let path = path
        .as_deref()
        .map(serde_json::from_slice::<PathBuf>)
        .transpose();
    if path
        .as_ref()
        .is_ok_and(|path| *path == terminal.transcript_path)
    {
        rekey_terminal_handoff(transaction, card, source, terminal.id)?;
    }
    // If any evidence is absent, the regular payload identity check still
    // refuses a different terminal ID.
    Ok(())
}

fn rekey_terminal_handoff(
    transaction: &Transaction<'_>,
    card: CardId,
    source: TerminalId,
    destination: TerminalId,
) -> Result<()> {
    let owned: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM terminal_recipes WHERE terminal_id = ?1)",
        [destination.to_string()],
        |row| row.get(0),
    )?;
    if owned {
        return Err(invalid_state!(
            "card {card} has an invalid chat/terminal conversion"
        ));
    }
    // Move the terminal key and its transcript metadata together.
    // Deferral preserves offsets instead of deleting transcript evidence.
    transaction.pragma_update(None, "defer_foreign_keys", true)?;
    let moved = transaction.execute(
        "UPDATE terminal_recipes SET terminal_id = ?1 WHERE card_id = ?2 AND terminal_id = ?3",
        params![
            destination.to_string(),
            card.to_string(),
            source.to_string()
        ],
    )?;
    if moved == 1 {
        transaction.execute(
            "UPDATE transcript_metadata SET terminal_id = ?1 WHERE terminal_id = ?2",
            params![destination.to_string(), source.to_string()],
        )?;
    }
    Ok(())
}

fn source_chat_launch_matches(source: &TerminalSession, session: &crate::chat::Session) -> bool {
    if let Some(recipe) = source.agent_resume_recipe() {
        return recipe == session.launch.recipe
            && crate::model::agent_recovery::resume_recipe(&recipe)
                == session.launch.terminal_recipe();
    }
    source
        .resume_hint
        .as_deref()
        .and_then(crate::model::agent_recovery::observed_launch_from_hint)
        .as_ref()
        == Some(&session.launch.recipe)
        || source.launch == session.launch.recipe
}

/// A retained Claude actor has already stopped its exact CLI. Its saved chat
/// has no paired terminal, so verify the named source from the window's row.
fn retained_claude_replaces_terminal(
    session: &crate::chat::Session,
    recipe: &crate::model::LaunchRecipe,
    continuity: &crate::model::TerminalContinuity,
) -> bool {
    use crate::{
        agent::Provider,
        chat::NativeContinuity,
        model::{TerminalContinuity, agent_recovery::resume_recipe},
    };

    let provider = Provider::Claude;
    if session.launch.provider != provider
        || !matches!(
            session.native_continuity,
            NativeContinuity::RetainedClaudeActor { .. }
        )
        || !session.has_valid_native_continuity()
        || Provider::from_program(&recipe.program) != Some(provider)
    {
        return false;
    }
    let source_matches = match continuity {
        // The exit event can reach the window before the confirmed chat.
        // The saved terminal still names the exact recipe the chat took over.
        TerminalContinuity::RelaunchAvailable {
            recipe: ended,
            last_exit: Some(_),
        } => ended == recipe,
        TerminalContinuity::Exited { .. } => true,
        _ => continuity.live_proof() == session.proof,
    };
    if !source_matches {
        return false;
    }
    let Some((mut expected, mut actual)) =
        resume_recipe(recipe).zip(resume_recipe(&session.launch.recipe))
    else {
        return false;
    };
    if provider.resume_id(&expected.arguments) != session.launch.session_id.as_deref() {
        return false;
    }
    // The daemon captures the foreground CLI's runtime search path and shell.
    // Provider selection, permissions and account configuration must agree.
    for recipe in [&mut expected, &mut actual] {
        recipe.environment.remove("PATH");
        recipe.environment.remove("SHELL");
    }
    expected == actual
}

fn exact_chat_resume(session: &crate::chat::Session) -> Option<crate::model::LaunchRecipe> {
    session.launch.terminal_recipe()
}

/// Whether `view` is the CLI the daemon opened for a native Codex thread.
///
/// A native thread has no CLI until its return asks for one, and the daemon
/// then opens it under the chat's own identity, running the chat's exact
/// resume, in the host session the chat was proven live in. That view is
/// the one source a chat may gain after it was saved, and the card may move
/// between the two like any chat and the CLI it came from.
fn codex_cli_view(session: &crate::chat::Session, view: &TerminalSession) -> bool {
    let proof = view.continuity.live_proof();
    session.launch.provider == crate::agent::Provider::Codex
        && view.id == session.id
        && view.owned_codex_listener == session.owned_codex_listener
        && exact_chat_resume(session).as_ref() == Some(&view.launch)
        && proof.is_some()
        && proof == session.proof
}

fn validate_chat_identity(
    transaction: &Transaction<'_>,
    card: CardId,
    session: &crate::chat::Session,
    previous: Option<&ExistingCard>,
) -> Result<()> {
    if !session.has_valid_native_continuity() {
        return Err(invalid_state!(
            "chat card {card} has invalid native continuity evidence"
        ));
    }
    if session.owned_codex_listener.is_some() && !session.owns_codex_listener() {
        return Err(invalid_state!(
            "chat card {card} has invalid owned listener evidence"
        ));
    }
    if session
        .terminal
        .as_ref()
        .is_some_and(|source| source.id != session.id)
    {
        return Err(invalid_state!("chat card {card} changed source identity"));
    }
    if let Some(previous) = previous.filter(|previous| previous.kind == PersistedCardKind::Chat)
        && let Some(stored) = stored_chat_session(transaction, card, previous)?
        && let Some(check) = chat_identity_change(&stored, session)
    {
        return Err(StoreError::InvalidState(Violation::new(
            check,
            check.replace("{card}", &card.to_string()),
        )));
    }
    Ok(())
}

/// The conversation a stored chat card row holds, which a write of the card is
/// checked against. `None` when `previous` is a row storage could not restore
/// and this is what it could not decode; see [`checked_content`].
fn stored_chat_session(
    transaction: &Transaction<'_>,
    card: CardId,
    previous: &ExistingCard,
) -> Result<Option<crate::chat::Session>> {
    let content = stored_chat_content(transaction, card)?;
    checked_content(card, "chat card", &content, previous)
}

fn stored_chat_content(transaction: &Transaction<'_>, card: CardId) -> Result<Vec<u8>> {
    Ok(transaction.query_row(
        "SELECT content_json FROM cards WHERE card_id = ?1",
        [card.to_string()],
        // A missing payload is as undecodable as a malformed one.
        |row| nullable_chat_content(row, 0),
    )?)
}

fn nullable_chat_content(row: &rusqlite::Row<'_>, column: usize) -> rusqlite::Result<Vec<u8>> {
    match row.get_ref(column)? {
        rusqlite::types::ValueRef::Null => Ok(Vec::new()),
        _ => column_bytes(row, column),
    }
}

/// Decodes stored content that a write of `card` is checked against.
///
/// A row storage could not restore ([`ExistingCard::unreadable`]) may hold
/// content that does not decode. Then there is nothing to check the write
/// against, and `None` lets the write replace the row: the window never held
/// the card, and refusing the copy it is now offered, such as a shared view's
/// pane, would refuse it on every flush. Content that does decode is checked
/// as for any other row, and so is every row the window restored.
fn checked_content<T: DeserializeOwned>(
    card: CardId,
    kind: &str,
    content: &[u8],
    previous: &ExistingCard,
) -> Result<Option<T>> {
    match from_json_bytes(kind, content) {
        Ok(content) => Ok(Some(content)),
        Err(error) if previous.unreadable => {
            tracing::warn!(
                %card,
                %error,
                "replacing a card row that could not be restored without checking it"
            );
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// What about the conversation chat payload `stored` binds would change if
/// `session` replaced it, which only an explicit replacement may do, as the
/// [`Violation`] check an ordinary write of `session` breaks, with `{card}`
/// standing for the card. `None` when an ordinary write can take `session`.
pub fn chat_identity_change(
    stored: &crate::chat::Session,
    session: &crate::chat::Session,
) -> Option<&'static str> {
    if stored.id != session.id {
        Some("chat card {card} changed conversation identity (identity)")
    } else if stored.launch.provider != session.launch.provider {
        Some("chat card {card} changed conversation identity (provider)")
    } else if stored.native_continuity.retains_provider()
        && stored.native_continuity != session.native_continuity
    {
        Some("chat card {card} changed conversation identity (native continuity)")
    } else if stored.owned_codex_listener != session.owned_codex_listener
        && !(stored.owned_codex_listener.is_none()
            && session.owns_codex_listener()
            && session
                .proof
                .as_ref()
                .is_some_and(HostSessionProof::is_complete))
    {
        Some("chat card {card} changed conversation identity (owned listener)")
    } else if stored.launch.recipe != session.launch.recipe
        // Before it begins, a chat's recipe holds only launch options -
        // account, model, permissions - and no conversation to protect.
        && !(stored.is_unstarted() && session.is_unstarted())
        // The daemon gives a new Codex thread its own listener as it
        // starts it, so the started thread comes back naming that
        // endpoint where it had asked for one.
        && !stored.resolved_to_owned_codex_listener(session)
    {
        Some("chat card {card} changed conversation identity (launch recipe)")
    } else if stored.terminal != session.terminal
        && !session.retains_native_pair_from(stored)
        && !(stored.terminal.is_none()
            && session
                .terminal
                .as_ref()
                .is_some_and(|view| codex_cli_view(session, view)))
    {
        Some("chat card {card} changed conversation identity (source terminal)")
    } else if stored.launch.session_id != session.launch.session_id
        && (stored.launch.session_id.is_some() || stored.has_unnamed_retained_claude_actor())
        && (stored.proof.is_none() || stored.proof != session.proof)
    {
        Some("chat card {card} changed conversation identity (provider conversation)")
    } else {
        None
    }
}

/// Everything a card write binds, materialized once.
///
/// The content fingerprint is derived from exactly these values, which is what
/// makes skipping an unchanged card provably equivalent to writing it: a field
/// that would change the stored bytes cannot fail to change the fingerprint,
/// because the fingerprint is computed from the stored bytes themselves rather
/// than from a hand-maintained list of [`CardState`] fields.
struct CardWrite<'card> {
    ordinal: i64,
    existence_json: String,
    content_json: Option<String>,
    payload: CardPayloadWrite<'card>,
    content_hash: i64,
}

#[cfg(test)]
thread_local! {
    /// How many [`CardWrite`]s this thread has built: what a flush pays per
    /// card it offers to storage, whether or not the card is then written.
    static CARD_WRITES_BUILT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

enum CardPayloadWrite<'card> {
    Terminal {
        terminal_id: String,
        recovery_origin: Option<String>,
        predecessor: Option<String>,
        owned_codex_listener: Option<String>,
        recipe_json: String,
        continuity_json: String,
        resume_hint: Option<&'card str>,
        transcript_path_json: Option<String>,
    },
    Browser {
        browser_id: String,
        current_url: String,
        history_json: String,
        history_index: i64,
        scroll_x: f64,
        scroll_y: f64,
        fidelity: &'static str,
    },
    /// Chat, pull-request and repository cards keep their whole payload in the
    /// `cards.content_json` column, and the utility panes have none, so there
    /// is no side table to write.
    Inline,
}

impl<'card> CardWrite<'card> {
    fn build(
        workspace_id: &str,
        card_id: &str,
        ordinal: usize,
        card: &'card CardState,
        kind: PersistedCardKind,
    ) -> Result<Self> {
        #[cfg(test)]
        CARD_WRITES_BUILT.with(|built| built.set(built.get() + 1));
        let ordinal = usize_to_i64(ordinal, "card ordinal")?;
        if let CardKind::Terminal(terminal) = &card.kind
            && terminal.owned_codex_listener.is_some()
            && !terminal.owns_codex_listener()
        {
            return Err(invalid_state!(
                "terminal card {card_id} has invalid owned listener evidence"
            ));
        }
        let existence_json = to_json(&card.existence)?;
        let content_json = match &card.kind {
            CardKind::Chat(session) => Some(to_json(session)?),
            CardKind::PullRequests(view) => Some(to_json(view)?),
            CardKind::Repository(view) => Some(to_json(view)?),
            CardKind::Terminal(_)
            | CardKind::Browser(_)
            | CardKind::Settings
            | CardKind::Accounts
            | CardKind::Automations
            | CardKind::Work => None,
        };
        let payload = match &card.kind {
            CardKind::Terminal(terminal) => CardPayloadWrite::Terminal {
                terminal_id: terminal.id.to_string(),
                recovery_origin: terminal.recovery_origin.map(|id| id.to_string()),
                predecessor: terminal.predecessor.map(|id| id.to_string()),
                owned_codex_listener: terminal
                    .owned_codex_listener
                    .as_ref()
                    .map(to_json)
                    .transpose()?,
                recipe_json: to_json(&terminal.launch)?,
                continuity_json: to_json(&terminal.continuity)?,
                resume_hint: terminal.resume_hint.as_deref(),
                transcript_path_json: terminal.transcript_path.as_ref().map(to_json).transpose()?,
            },
            CardKind::Browser(browser) => {
                let descriptor = browser.durable_descriptor();
                validate_browser_descriptor(&descriptor)?;
                CardPayloadWrite::Browser {
                    browser_id: descriptor.id.to_string(),
                    current_url: descriptor.current_url.as_str().to_owned(),
                    history_json: to_json(&descriptor.history)?,
                    history_index: usize_to_i64(descriptor.history_index, "browser history index")?,
                    scroll_x: descriptor.scroll_x,
                    scroll_y: descriptor.scroll_y,
                    fidelity: match descriptor.fidelity {
                        BrowserRestoreFidelity::HistoryAndScroll => "history_and_scroll",
                        BrowserRestoreFidelity::UrlOnly => "url_only",
                        BrowserRestoreFidelity::ExactLive => {
                            return Err(invalid_state!(
                                "exact-live browser fidelity is not durable"
                            ));
                        }
                    },
                }
            }
            CardKind::Chat(_)
            | CardKind::PullRequests(_)
            | CardKind::Repository(_)
            | CardKind::Settings
            | CardKind::Accounts
            | CardKind::Automations
            | CardKind::Work => CardPayloadWrite::Inline,
        };

        let mut hasher = ContentHasher::new();
        hasher
            .text(workspace_id)
            .text(card_id)
            .integer(ordinal.cast_unsigned())
            .text(&card.title)
            .real(f64::from(card.width_fraction))
            .text(&existence_json)
            .text(kind.as_str())
            .optional_text(content_json.as_deref());
        match &payload {
            CardPayloadWrite::Terminal {
                terminal_id,
                recovery_origin,
                predecessor,
                owned_codex_listener,
                recipe_json,
                continuity_json,
                resume_hint,
                transcript_path_json,
            } => {
                hasher
                    .text("terminal")
                    .text(terminal_id)
                    .optional_text(recovery_origin.as_deref())
                    .optional_text(predecessor.as_deref())
                    .optional_text(owned_codex_listener.as_deref())
                    .text(recipe_json)
                    .text(continuity_json)
                    .optional_text(*resume_hint)
                    .optional_text(transcript_path_json.as_deref());
            }
            CardPayloadWrite::Browser {
                browser_id,
                current_url,
                history_json,
                history_index,
                scroll_x,
                scroll_y,
                fidelity,
            } => {
                hasher
                    .text("browser")
                    .text(browser_id)
                    .text(current_url)
                    .text(history_json)
                    .integer(history_index.cast_unsigned())
                    .real(*scroll_x)
                    .real(*scroll_y)
                    .text(fidelity);
            }
            CardPayloadWrite::Inline => {
                hasher.text("inline");
            }
        }

        Ok(Self {
            ordinal,
            existence_json,
            content_json,
            payload,
            content_hash: hasher.finish(),
        })
    }
}

/// A deterministic 64-bit content fingerprint.
///
/// The value is persisted in `cards.content_hash`, so the algorithm has to stay
/// byte-identical across builds and toolchains; `std`'s `DefaultHasher`
/// explicitly makes no such promise. FNV-1a plus a splitmix64 avalanche costs a
/// few instructions per byte and diffuses well enough that two distinct card
/// payloads collide with probability around 2^-64, and the only consequence of
/// a collision would be one skipped rewrite.
struct ContentHasher(u64);

const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

impl ContentHasher {
    fn new() -> Self {
        Self(FNV_OFFSET_BASIS)
    }

    fn byte(&mut self, byte: u8) {
        self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(FNV_PRIME);
    }

    fn integer(&mut self, value: u64) -> &mut Self {
        for byte in value.to_le_bytes() {
            self.byte(byte);
        }
        self
    }

    fn real(&mut self, value: f64) -> &mut Self {
        self.integer(value.to_bits())
    }

    /// Length-prefixed so that field boundaries cannot alias: `("ab", "c")` must
    /// not fingerprint the same as `("a", "bc")`.
    fn text(&mut self, value: &str) -> &mut Self {
        self.integer(value.len() as u64);
        for byte in value.as_bytes() {
            self.byte(*byte);
        }
        self
    }

    fn optional_text(&mut self, value: Option<&str>) -> &mut Self {
        match value {
            Some(value) => self.integer(1).text(value),
            None => self.integer(0),
        }
    }

    fn finish(&self) -> i64 {
        let mut value = self.0;
        value ^= value >> 30;
        value = value.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value ^= value >> 27;
        value = value.wrapping_mul(0x94d0_49bb_1331_11eb);
        value ^= value >> 31;
        value.cast_signed()
    }
}

fn save_card_payload(
    transaction: &Transaction<'_>,
    card_id: &str,
    write: &CardWrite<'_>,
    generation: u64,
    timestamp: i64,
) -> Result<()> {
    match &write.payload {
        CardPayloadWrite::Terminal {
            terminal_id,
            recovery_origin,
            predecessor,
            owned_codex_listener,
            recipe_json,
            continuity_json,
            resume_hint,
            transcript_path_json,
        } => {
            ensure_payload_identity(
                transaction,
                &TERMINAL_PAYLOAD_IDENTITY,
                terminal_id,
                card_id,
            )?;
            transaction
                .prepare_cached(UPSERT_TERMINAL_RECIPE)?
                .execute(params![
                    terminal_id,
                    card_id,
                    u64_to_i64(generation, "terminal recipe generation")?,
                    recipe_json,
                    continuity_json,
                    resume_hint,
                    timestamp,
                    recovery_origin,
                    owned_codex_listener,
                    predecessor,
                ])?;
            if let Some(path_json) = transcript_path_json {
                transaction
                    .prepare_cached(UPSERT_TRANSCRIPT_PATH)?
                    .execute(params![terminal_id, 0_i64, path_json, timestamp])?;
            }
        }
        CardPayloadWrite::Browser {
            browser_id,
            current_url,
            history_json,
            history_index,
            scroll_x,
            scroll_y,
            fidelity,
        } => {
            ensure_payload_identity(transaction, &BROWSER_PAYLOAD_IDENTITY, browser_id, card_id)?;
            transaction
                .prepare_cached(UPSERT_BROWSER_RESTORE)?
                .execute(params![
                    browser_id,
                    card_id,
                    u64_to_i64(generation, "browser generation")?,
                    current_url,
                    history_json,
                    history_index,
                    scroll_x,
                    scroll_y,
                    fidelity,
                    timestamp,
                ])?;
        }
        CardPayloadWrite::Inline => {}
    }
    Ok(())
}

fn replace_chat_identity_transaction(
    transaction: &Transaction<'_>,
    card_id: CardId,
    expected_id: TerminalId,
    replacement: &crate::chat::Session,
) -> Result<()> {
    let Some((kind, content)) = transaction
        .query_row(
            "SELECT kind_tag, content_json FROM cards WHERE card_id = ?1",
            [card_id.to_string()],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
        )
        .optional()?
    else {
        // The card has not reached storage yet; the snapshot following this
        // operation stores it with the replacement as its first conversation.
        return Ok(());
    };
    if kind != PersistedCardKind::Chat.as_str() {
        return Err(invalid_state!("card {card_id} is not a chat card"));
    }
    let content = content.ok_or_else(|| {
        StoreError::corrupt_row("chat payload", format!("card {card_id} has no payload"))
    })?;
    let stored: crate::chat::Session = from_json("chat card", &content)?;
    if &stored == replacement {
        return Ok(());
    }
    if stored.id != expected_id {
        return Err(invalid_state!(
            "chat card {card_id} expected conversation {expected_id}, found {}",
            stored.id
        ));
    }
    // Only a conversation that has not begun replaces another this way. One
    // that names a native session, or a daemon that proved it, has to reach
    // storage through a snapshot, which checks that proof.
    if replacement.launch.session_id.is_some() || replacement.proof.is_some() {
        return Err(invalid_state!(
            "chat card {card_id} can only be replaced by a conversation that has not begun"
        ));
    }
    // It may keep the CLI the card already pairs with, launched the same way
    // under the same identity, but never gain one.
    if replacement.terminal.is_some()
        && (replacement.terminal != stored.terminal
            || replacement.id != stored.id
            || replacement.launch.provider != stored.launch.provider
            || replacement.launch.recipe != stored.launch.recipe)
    {
        return Err(invalid_state!(
            "chat card {card_id} cannot take a source terminal with a new conversation"
        ));
    }
    transaction.execute(
        "UPDATE cards SET content_json = ?1, updated_at_unix_ms = ?2 WHERE card_id = ?3",
        params![to_json(replacement)?, now_unix_ms(), card_id.to_string()],
    )?;
    // As with a terminal relaunch, the payload changed behind the snapshot
    // lane's back, so the next snapshot must take the full write path.
    transaction.execute(INVALIDATE_CARD_HASH, [card_id.to_string()])?;
    Ok(())
}

fn adopt_chat_identity_transaction(
    transaction: &Transaction<'_>,
    card_id: CardId,
    expected_id: TerminalId,
    canonical: &crate::chat::Session,
) -> Result<()> {
    let Some((kind, content)) = transaction
        .query_row(
            "SELECT kind_tag, content_json FROM cards WHERE card_id = ?1",
            [card_id.to_string()],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
        )
        .optional()?
    else {
        // The snapshot following this operation stores the card as it is.
        return Ok(());
    };
    if kind != PersistedCardKind::Chat.as_str() {
        return Err(invalid_state!("card {card_id} is not a chat card"));
    }
    let content = content.ok_or_else(|| {
        StoreError::corrupt_row("chat payload", format!("card {card_id} has no payload"))
    })?;
    let stored: crate::chat::Session = from_json("chat card", &content)?;
    if chat_identity_change(&stored, canonical).is_none() {
        // Already there, or this window's own writes reached that
        // conversation: the snapshot that follows may make what remains.
        return Ok(());
    }
    if stored.id != expected_id {
        return Err(invalid_state!(
            "chat card {card_id} expected conversation {expected_id}, found {}",
            stored.id
        ));
    }
    // The canonical conversation carries the same evidence a new card would.
    validate_chat_identity(transaction, card_id, canonical, None)?;
    transaction.execute(
        "UPDATE cards SET content_json = ?1, updated_at_unix_ms = ?2 WHERE card_id = ?3",
        params![to_json(canonical)?, now_unix_ms(), card_id.to_string()],
    )?;
    transaction.execute(INVALIDATE_CARD_HASH, [card_id.to_string()])?;
    Ok(())
}

fn archived_terminal_compatibility_fields() -> Result<String> {
    #[derive(Serialize)]
    struct CompatibilityFields {
        launch: crate::model::LaunchRecipe,
        continuity: TerminalContinuity,
    }

    // v0.2.4 decodes a full TerminalSession when it counts transcript claims.
    // The closed archive row has no executable or recoverable process.
    to_json(&CompatibilityFields {
        launch: crate::model::LaunchRecipe {
            program: String::new(),
            arguments: Vec::new(),
            working_directory: PathBuf::new(),
            environment: BTreeMap::new(),
            unset_environment: BTreeSet::new(),
        },
        continuity: TerminalContinuity::Failed {
            typed_error: crate::model::RuntimeError {
                code: "archived_transcript".into(),
                message: "Archived transcript has no process to resume".into(),
            },
            retryable: false,
        },
    })
}

fn save_prior_terminal_output(
    transaction: &Transaction<'_>,
    origin_card_id: Option<CardId>,
    terminal_id: TerminalId,
    path: Option<&Path>,
) -> Result<()> {
    use sha2::Digest;

    #[derive(Serialize)]
    struct PriorTerminalOutput<'a> {
        id: TerminalId,
        transcript_path: Option<&'a Path>,
        #[serde(skip_serializing_if = "Option::is_none")]
        origin_card_id: Option<CardId>,
    }
    let payload = to_json(&PriorTerminalOutput {
        id: terminal_id,
        transcript_path: path,
        origin_card_id,
    })?;
    let mut hash = sha2::Sha256::new();
    hash.update(b"cagents archived terminal transcript\0");
    hash.update(payload.as_bytes());
    let digest = hash.finalize();
    let mut card_bytes = [0; 16];
    card_bytes.copy_from_slice(&digest[..16]);
    let card_id = uuid::Builder::from_custom_bytes(card_bytes).into_uuid();

    let timestamp = now_unix_ms();
    let closed = to_json(&Existence::Closed {
        tombstone: Tombstone {
            operation_id: None,
            closed_at_unix_ms: timestamp,
            reason: Some("prior terminal output".into()),
        },
    })?;
    transaction
        .prepare_cached(
            "INSERT INTO workspaces
                 (workspace_id, generation, schema_version, existence_json, updated_at_unix_ms)
             VALUES (?1, 0, 1, ?2, ?3)
             ON CONFLICT(workspace_id) DO NOTHING",
        )?
        .execute(params![TRANSCRIPT_ARCHIVE_WORKSPACE, closed, timestamp])?;
    // Keep the archive ID stable across payload changes so a retry can reuse it.
    transaction
        .prepare_cached(
            "INSERT INTO cards
                 (card_id, workspace_id, ordinal, generation, title, width_fraction,
                  existence_json, kind_tag, content_json, updated_at_unix_ms)
             VALUES (?1, ?2, 0, 0, '', 1.0, ?3, 'terminal', json_patch(?4, ?5), ?6)
             ON CONFLICT(card_id) DO NOTHING",
        )?
        .execute(params![
            card_id.to_string(),
            TRANSCRIPT_ARCHIVE_WORKSPACE,
            closed,
            payload,
            archived_terminal_compatibility_fields()?,
            timestamp,
        ])?;
    Ok(())
}

fn save_prior_terminal_outputs(
    transaction: &Transaction<'_>,
    card: CardId,
    outputs: &[PriorTerminalTranscript],
) -> Result<()> {
    for output in outputs {
        save_prior_terminal_output(
            transaction,
            Some(card),
            output.terminal_id,
            output.path.as_deref(),
        )?;
    }
    Ok(())
}

fn backfill_prior_terminal_output(transaction: &Transaction<'_>) -> Result<()> {
    let repairable = {
        // The claim only depends on the payload. A raw SQLite row ID lets us
        // repair it even if its synthetic card ID is unreadable.
        let mut statement = transaction.prepare(&format!(
            "SELECT rowid, content_json FROM cards
             WHERE workspace_id = ?1 AND {COMPACT_TERMINAL_ARCHIVE}"
        ))?;
        let mut rows = statement.query([TRANSCRIPT_ARCHIVE_WORKSPACE])?;
        let mut cards = Vec::new();
        while let Some(row) = rows.next()? {
            if from_json_bytes::<ArchivedTerminalTranscript>(
                "archived terminal",
                &column_bytes(row, 1)?,
            )
            .is_ok()
            {
                cards.push(row.get::<_, i64>(0)?);
            }
        }
        cards
    };
    if !repairable.is_empty() {
        let fields = archived_terminal_compatibility_fields()?;
        let mut update = transaction.prepare_cached(
            "UPDATE cards SET content_json = json_patch(content_json, ?1) WHERE rowid = ?2",
        )?;
        for card in repairable {
            update.execute(params![fields, card])?;
        }
    }
    let mut migrated = Vec::new();
    {
        let mut statement =
            transaction.prepare("SELECT key, value FROM metadata WHERE key GLOB ?1")?;
        let mut rows = statement.query([format!("{PRIOR_TERMINAL_OUTPUT_PREFIX}*")])?;
        while let Some(row) = rows.next()? {
            let key: String = row.get(0)?;
            let prior = match from_json_bytes::<SavedPriorTerminalOutput>(
                "prior terminal output",
                &column_bytes(row, 1)?,
            ) {
                Ok(prior) => prior,
                Err(_) => {
                    tracing::warn!(%key, "could not read prior terminal output");
                    continue;
                }
            };
            let origin_card_id = key
                .strip_prefix(PRIOR_TERMINAL_OUTPUT_PREFIX)
                .and_then(|ids| ids.split_once(':'))
                .and_then(|(card, _)| card.parse().ok());
            if prior.paths.is_empty() {
                save_prior_terminal_output(transaction, origin_card_id, prior.terminal_id, None)?;
            }
            for path in &prior.paths {
                save_prior_terminal_output(
                    transaction,
                    origin_card_id,
                    prior.terminal_id,
                    Some(path),
                )?;
            }
            migrated.push(key);
        }
    }
    let mut delete = transaction.prepare_cached("DELETE FROM metadata WHERE key = ?1")?;
    for key in migrated {
        delete.execute([key])?;
    }
    Ok(())
}

fn backfill_peer_prior_terminal_output(path: &Path) -> Result<()> {
    let mut connection = Connection::open_with_flags(
        crate::secure_file::sqlite_path(path),
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    connection.busy_timeout(Duration::from_millis(100))?;
    connection.pragma_update(None, "foreign_keys", true)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let version: u32 = transaction.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version != CURRENT_SCHEMA_VERSION {
        return Err(invalid_state!(
            "prior terminal output backfill requires the current store schema"
        ));
    }
    backfill_prior_terminal_output(&transaction)?;
    transaction.commit()?;
    Ok(())
}

fn replace_terminal_identity_transaction(
    transaction: &Transaction<'_>,
    card_id: CardId,
    expected_terminal_id: TerminalId,
    replacement: &TerminalSession,
    previous_output: &[PriorTerminalTranscript],
) -> Result<()> {
    if replacement.id == expected_terminal_id {
        return Err(invalid_state!(
            "terminal relaunch for card {card_id} must use a fresh terminal identity"
        ));
    }
    let TerminalContinuity::RelaunchAvailable { recipe, .. } = &replacement.continuity else {
        return Err(invalid_state!(
            "replacement terminal {} must be relaunchable",
            replacement.id
        ));
    };
    if recipe != &replacement.launch {
        return Err(invalid_state!(
            "replacement terminal {} has mismatched launch recipes",
            replacement.id
        ));
    }

    let archived_owner = if let Some((existing_card, existence)) = transaction
        .query_row(
            "SELECT t.card_id, c.existence_json FROM terminal_recipes t
             JOIN cards c ON c.card_id = t.card_id WHERE t.terminal_id = ?1",
            [replacement.id.to_string()],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?
        && existing_card != card_id.to_string()
    {
        let existence: Existence = from_json("card existence", &existence)?;
        if !matches!(existence, Existence::Closed { .. }) {
            return Err(invalid_state!(
                "terminal_id {} already belongs to card {existing_card}",
                replacement.id
            ));
        }
        Some(parse_id::<CardId>("card", &existing_card)?)
    } else {
        None
    };

    let Some(kind) = transaction
        .query_row(
            "SELECT kind_tag FROM cards WHERE card_id = ?1",
            [card_id.to_string()],
            |row| row.get::<_, String>(0),
        )
        .optional()?
    else {
        if archived_owner.is_some() {
            return Err(invalid_state!(
                "terminal card {card_id} must be saved before adopting a closed card's terminal"
            ));
        }
        // A terminal can exit before its first debounced workspace snapshot.
        // The following snapshot establishes the fresh identity. This write
        // can still preserve the outputs from attempts that preceded it.
        return save_prior_terminal_outputs(transaction, card_id, previous_output);
    };
    if kind != PersistedCardKind::Terminal.as_str() {
        return Err(invalid_state!("card {card_id} is not a terminal card"));
    }

    let (actual_terminal_id, generation, saved_output) = transaction
        .query_row(
            "SELECT recipe.terminal_id, recipe.generation, transcript.path_json
             FROM terminal_recipes AS recipe
             LEFT JOIN transcript_metadata AS transcript ON recipe.terminal_id = transcript.terminal_id
             WHERE recipe.card_id = ?1",
            [card_id.to_string()],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?, row.get::<_, Option<String>>(2)?)),
        )
        .optional()?
        .ok_or_else(|| {
            StoreError::corrupt_row(
                "terminal payload",
                format!("card {card_id} has no terminal payload"),
            )
        })?;
    if actual_terminal_id == replacement.id.to_string() {
        return save_prior_terminal_outputs(transaction, card_id, previous_output);
    }
    if actual_terminal_id != expected_terminal_id.to_string() {
        return Err(invalid_state!(
            "terminal card {card_id} expected identity {expected_terminal_id}, found {actual_terminal_id}"
        ));
    }
    let recipe_json = to_json(&replacement.launch)?;
    let continuity_json = to_json(&replacement.continuity)?;
    let timestamp = now_unix_ms();
    if let Some(owner) = archived_owner {
        let archived = load_terminal_record(transaction, owner)?;
        transaction.execute(
            "UPDATE cards SET content_json = ?1, content_hash = NULL, updated_at_unix_ms = ?2
             WHERE card_id = ?3",
            params![to_json(&archived)?, timestamp, owner.to_string()],
        )?;
    }
    let saved_output: Option<PathBuf> = saved_output
        .as_deref()
        .map(|path| from_json("transcript path", path))
        .transpose()?;
    save_prior_terminal_output(
        transaction,
        Some(card_id),
        expected_terminal_id,
        saved_output.as_deref(),
    )?;
    save_prior_terminal_outputs(transaction, card_id, previous_output)?;
    transaction.execute(
        "DELETE FROM transcript_metadata WHERE terminal_id = ?1",
        [expected_terminal_id.to_string()],
    )?;
    let deleted = transaction.execute(
        "DELETE FROM terminal_recipes WHERE terminal_id = ?1 AND card_id = ?2",
        params![expected_terminal_id.to_string(), card_id.to_string()],
    )?;
    if deleted != 1 {
        return Err(invalid_state!(
            "terminal identity {expected_terminal_id} changed during relaunch"
        ));
    }
    // A closed historical owner has just been archived. Updating this same
    // terminal row transfers ownership without dropping its transcript metadata.
    transaction.execute(
        UPSERT_TERMINAL_RECIPE,
        params![
            replacement.id.to_string(),
            card_id.to_string(),
            generation,
            recipe_json,
            continuity_json,
            replacement.resume_hint,
            timestamp,
            replacement.recovery_origin.map(|id| id.to_string()),
            replacement
                .owned_codex_listener
                .as_ref()
                .map(to_json)
                .transpose()?,
            replacement.predecessor.map(|id| id.to_string()),
        ],
    )?;
    if let Some(path) = &replacement.transcript_path {
        transaction.execute(
            UPSERT_TRANSCRIPT_PATH,
            params![
                replacement.id.to_string(),
                generation,
                to_json(path)?,
                timestamp
            ],
        )?;
    }
    // This path rewrote the card's terminal payload behind the snapshot lane's
    // back, so the card's fingerprint no longer describes what is stored.
    // Clearing it forces the next snapshot to take the full write path, which
    // is what makes `ensure_payload_identity` still reject a snapshot that is
    // carrying the superseded terminal identity.
    transaction.execute(INVALIDATE_CARD_HASH, [card_id.to_string()])?;
    Ok(())
}

/// What every workspace snapshot has to satisfy before any of it is written.
pub fn validate_workspace(state: &WorkspaceState) -> Result<()> {
    let mut cards = HashMap::with_capacity(state.cards.len());
    for card in &state.cards {
        if !card.width_fraction.is_finite() || card.width_fraction <= 0.0 {
            return Err(invalid_state!(
                "card {} has invalid width fraction {}",
                card.id,
                card.width_fraction
            ));
        }
        if cards.insert(card.id, (card, None)).is_some() {
            return Err(invalid_state!(
                "workspace {} contains duplicate card {}",
                state.id,
                card.id
            ));
        }
    }
    if let Some(focused) = state.focused
        && !cards
            .get(&focused)
            .is_some_and(|(card, _)| card.existence.is_open())
    {
        return Err(invalid_state!(
            "workspace {} focuses missing or closed card {}",
            state.id,
            focused
        ));
    }
    let mut channel_ids = BTreeSet::new();
    for channel in &state.channels {
        if !channel_ids.insert(channel.id) {
            return Err(invalid_state!("duplicate channel {}", channel.id));
        }
        for id in &channel.cards {
            match cards.get_mut(id) {
                Some((_, owner)) if owner.is_none() => *owner = Some(channel.id),
                _ => {
                    return Err(invalid_state!(
                        "channel {} references missing or multiply owned card {id}",
                        channel.id
                    ));
                }
            }
        }
        if channel.focused.is_some_and(|id| {
            !cards
                .get(&id)
                .is_some_and(|(card, owner)| *owner == Some(channel.id) && card.existence.is_open())
        }) {
            return Err(invalid_state!("channel {} has invalid focus", channel.id));
        }
    }
    if state
        .active_channel
        .is_some_and(|id| !channel_ids.contains(&id))
    {
        return Err(invalid_state!("active channel is missing"));
    }
    Ok(())
}

/// Repairs the navigation references a dropped card leaves dangling.
///
/// Restoring a workspace without one of its cards is only useful if the result
/// is still *savable*: [`validate_workspace`] rejects a focus or a channel
/// membership that names a card the workspace does not contain, so leaving
/// them behind would trade one lost card for a workspace that can never be
/// written again.
fn retarget_dropped_cards(state: &mut WorkspaceState) {
    let open: HashSet<CardId> = state
        .cards
        .iter()
        .filter(|card| card.existence.is_open())
        .map(|card| card.id)
        .collect();
    if state
        .focused
        .is_some_and(|focused| !open.contains(&focused))
    {
        state.focused = state
            .cards
            .iter()
            .find(|card| card.existence.is_open())
            .map(|card| card.id);
    }
    normalize_project_channels(&mut state.channels, &mut state.active_channel, &open);
}

/// Which [`Existence`] state a stored card row is in, without the tombstone
/// it carries.
///
/// The save path reads this for every row a workspace owns on every flush, and
/// nearly all of those rows are closed. It needs the state alone, so it reads
/// the state alone: an open row is recognized by its bytes, and any other row
/// is checked for well-formed JSON naming a known state rather than decoded
/// into a tombstone nothing on that path looks at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StoredExistence {
    Open,
    Closing,
    Closed,
}

impl StoredExistence {
    fn parse(json: &str) -> Result<Self> {
        /// `Existence`'s external tags, with the content of each skipped.
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "snake_case")]
        enum Tag {
            Open,
            Closing(serde::de::IgnoredAny),
            Closed(serde::de::IgnoredAny),
        }
        if json == OPEN_EXISTENCE_JSON {
            return Ok(Self::Open);
        }
        Ok(match from_json::<Tag>("card existence", json)? {
            Tag::Open => Self::Open,
            Tag::Closing(_) => Self::Closing,
            Tag::Closed(_) => Self::Closed,
        })
    }

    fn is_open(self) -> bool {
        self == Self::Open
    }
}

/// How `Existence::Open` is stored, which `list_workspaces` also counts by.
const OPEN_EXISTENCE_JSON: &str = "\"open\"";

/// The stored shape of a card, as far as the save path needs to know it.
struct ExistingCard {
    kind: PersistedCardKind,
    existence: StoredExistence,
    /// Closed by the snapshot's omission rule, without a close operation.
    snapshot_absence: bool,
    generation: u64,
    /// Whether the row holds `content_json`. A terminal row that does holds the
    /// archived descriptor of a terminal another card has taken over.
    has_content: bool,
    /// `None` for rows written before schema v3, and for rows whose content was
    /// changed by a path that does not maintain the fingerprint. Either way it
    /// never matches a computed fingerprint, so the card is simply rewritten.
    content_hash: Option<i64>,
    /// Whether this is a row storage could not decode when it restored the
    /// workspace ([`UnrestoredCard`]). Its fingerprint describes content that
    /// cannot be read, so it does not show that an offer is already stored,
    /// and what it holds cannot be compared with an offer that replaces it.
    unreadable: bool,
    /// The host confirmed this source maps to the immutable snapshot's offered terminal.
    /// Only set for an unreadable row while saving that snapshot.
    verified_handoff_source: Option<TerminalId>,
}

fn existing_cards(
    transaction: &Transaction<'_>,
    workspace_id: &str,
) -> Result<BTreeMap<CardId, ExistingCard>> {
    let mut statement = transaction.prepare_cached(
        "SELECT card_id, kind_tag, existence_json, generation, content_hash,
                content_json IS NOT NULL
         FROM cards WHERE workspace_id = ?1",
    )?;
    let rows = statement.query_map([workspace_id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, Option<i64>>(4)?,
            row.get::<_, bool>(5)?,
        ))
    })?;
    let mut cards = BTreeMap::new();
    for row in rows {
        let (id, kind, existence_json, generation, content_hash, has_content) = row?;
        let existence = StoredExistence::parse(&existence_json)?;
        let snapshot_absence = existence == StoredExistence::Closed
            && existence_json.contains(SNAPSHOT_ABSENCE_REASON)
            && from_json("card existence", &existence_json)
                .is_ok_and(|state| is_snapshot_absence(&state));
        cards.insert(
            parse_id("card", &id)?,
            ExistingCard {
                kind: PersistedCardKind::parse(&kind)?,
                existence,
                snapshot_absence,
                generation: i64_to_u64(generation, "card generation")?,
                has_content,
                content_hash,
                unreadable: false,
                verified_handoff_source: None,
            },
        );
    }
    Ok(cards)
}

fn ensure_payload_identity(
    transaction: &Transaction<'_>,
    identity: &PayloadIdentity,
    payload_id: &str,
    card_id: &str,
) -> Result<()> {
    if let Some(existing_card) = transaction
        .prepare_cached(identity.card_by_payload)?
        .query_row([payload_id], |row| row.get::<_, String>(0))
        .optional()?
        && existing_card != card_id
    {
        return Err((identity.claimed)(payload_id, &existing_card));
    }

    if let Some(existing_id) = transaction
        .prepare_cached(identity.payload_by_card)?
        .query_row([card_id], |row| row.get::<_, String>(0))
        .optional()?
        && existing_id != payload_id
    {
        return Err((identity.replaced)(card_id, &existing_id, payload_id));
    }
    Ok(())
}

fn load_workspace_manifest_connection(
    connection: &Connection,
    id: WorkspaceId,
) -> Result<Option<WorkspaceManifest>> {
    let workspace = connection
        .query_row(
            "SELECT generation, schema_version, existence_json, focused_card_id,
                    updated_at_unix_ms
             FROM workspaces WHERE workspace_id = ?1",
            [id.to_string()],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            },
        )
        .optional()?;
    let Some((generation, schema_version, existence, focused, updated_at)) = workspace else {
        return Ok(None);
    };

    let mut statement = connection.prepare(
        "SELECT card_id, generation, ordinal, title, width_fraction, existence_json, kind_tag
         FROM cards WHERE workspace_id = ?1 ORDER BY ordinal, card_id",
    )?;
    let rows = statement.query_map([id.to_string()], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, f64>(4)?,
            row.get::<_, String>(5)?,
            row.get::<_, String>(6)?,
        ))
    })?;
    let mut cards = Vec::new();
    for row in rows {
        let (card_id, card_generation, ordinal, title, width, card_existence, kind) = row?;
        cards.push(CardSummary {
            id: parse_id("card", &card_id)?,
            generation: i64_to_u64(card_generation, "card generation")?,
            ordinal: i64_to_usize(ordinal, "card ordinal")?,
            title,
            width_fraction: width as f32,
            existence: from_json("card existence", &card_existence)?,
            kind: PersistedCardKind::parse(&kind)?,
        });
    }

    let mut channels = metadata(
        connection,
        &format!("workspace:{id}:navigation:{CHANNELS_FIELD}"),
    )?
    .map(|value| from_json("workspace channels", &value))
    .transpose()?
    .unwrap_or_default();
    let mut active_channel = metadata(
        connection,
        &format!("workspace:{id}:navigation:{ACTIVE_CHANNEL_FIELD}"),
    )?
    .map(|value| from_json("workspace active channel", &value))
    .transpose()?
    .flatten();
    normalize_project_channels(
        &mut channels,
        &mut active_channel,
        &cards
            .iter()
            .filter(|card| card.existence.is_open())
            .map(|card| card.id)
            .collect(),
    );

    Ok(Some(WorkspaceManifest {
        id,
        generation: i64_to_u64(generation, "workspace generation")?,
        schema_version: u32::try_from(schema_version)
            .map_err(|_| StoreError::corrupt_row("workspace schema version", schema_version))?,
        existence: from_json("workspace existence", &existence)?,
        focused: focused
            .as_deref()
            .map(|value| parse_id("card", value))
            .transpose()?,
        active_worktree: metadata(
            connection,
            &format!("workspace:{id}:navigation:active_worktree"),
        )?
        .map(|value| from_json("workspace active worktree", &value))
        .transpose()?
        .flatten(),
        worktree_focus: metadata(
            connection,
            &format!("workspace:{id}:navigation:worktree_focus"),
        )?
        .map(|value| from_json("workspace worktree focus", &value))
        .transpose()?
        .unwrap_or_default(),
        project_order: metadata(
            connection,
            &format!("workspace:{id}:navigation:project_order"),
        )?
        .map(|value| from_json("workspace project order", &value))
        .transpose()?
        .unwrap_or_default(),
        card_scopes: metadata(
            connection,
            &format!("workspace:{id}:navigation:card_scopes"),
        )?
        .map(|value| from_json("workspace card scopes", &value))
        .transpose()?
        .unwrap_or_default(),
        workspace_history: metadata(
            connection,
            &format!("workspace:{id}:navigation:workspace_history"),
        )?
        .map(|value| from_json("workspace history", &value))
        .transpose()?
        .unwrap_or_default(),
        repository_navigation: metadata(
            connection,
            &format!("workspace:{id}:navigation:repository_navigation"),
        )?
        .map(|value| from_json("workspace editor navigation", &value))
        .transpose()?
        .unwrap_or_default(),
        agent_updates: metadata(
            connection,
            &format!("workspace:{id}:navigation:agent_updates"),
        )?
        .map(|value| from_json("workspace unread agent updates", &value))
        .transpose()?
        .unwrap_or_default(),
        chat_drafts: metadata(
            connection,
            &format!("workspace:{id}:navigation:chat_drafts"),
        )?
        .map(|value| from_json("workspace chat drafts", &value))
        .transpose()?
        .unwrap_or_default(),
        chat_draft_attachments: metadata(
            connection,
            &format!("workspace:{id}:navigation:chat_draft_attachments"),
        )?
        .map(|value| from_json("workspace chat draft attachments", &value))
        .transpose()?
        .unwrap_or_default(),
        chat_draft_deliveries: metadata(
            connection,
            &format!("workspace:{id}:navigation:chat_draft_deliveries"),
        )?
        .map(|value| from_json("workspace chat draft deliveries", &value))
        .transpose()?
        .unwrap_or_default(),
        chat_draft_models: metadata(
            connection,
            &format!("workspace:{id}:navigation:chat_draft_models"),
        )?
        .map(|value| from_json("workspace chat draft models", &value))
        .transpose()?
        .unwrap_or_default(),
        chat_waiting_messages: metadata(
            connection,
            &format!("workspace:{id}:navigation:chat_waiting_messages"),
        )?
        .map(|value| from_json("workspace chat waiting messages", &value))
        .transpose()?
        .unwrap_or_default(),
        chat_update_held: metadata(
            connection,
            &format!("workspace:{id}:navigation:chat_update_held"),
        )?
        .map(|value| from_json("workspace prompts held for an update", &value))
        .transpose()?
        .unwrap_or_default(),
        kept_chat_drafts: metadata(
            connection,
            &format!("workspace:{id}:navigation:kept_chat_drafts"),
        )?
        .map(|value| from_json("workspace closed chat drafts", &value))
        .transpose()?
        .unwrap_or_default(),
        stopping_chats: metadata(
            connection,
            &format!("workspace:{id}:navigation:stopping_chats"),
        )?
        .map(|value| from_json("closed chats still stopping", &value))
        .transpose()?
        .unwrap_or_default(),
        pending_chat_close_acknowledgements: metadata(
            connection,
            &format!("workspace:{id}:navigation:pending_chat_close_acknowledgements"),
        )?
        .map(|value| from_json("pending chat close acknowledgements", &value))
        .transpose()?
        .unwrap_or_default(),
        pending_chat_pane_removals: metadata(
            connection,
            &format!("workspace:{id}:navigation:pending_chat_pane_removals"),
        )?
        .map(|value| from_json("pending chat pane removals", &value))
        .transpose()?
        .unwrap_or_default(),
        pending_pane_closes: metadata(
            connection,
            &format!("workspace:{id}:navigation:pending_pane_closes"),
        )?
        .map(|value| from_json("pending pane closes", &value))
        .transpose()?
        .unwrap_or_default(),
        local_only_cards: metadata(
            connection,
            &format!("workspace:{id}:navigation:local_only_cards"),
        )?
        .map(|value| from_json("local-only pane identities", &value))
        .transpose()?
        .unwrap_or_default(),
        pending_chat_admissions: metadata(
            connection,
            &format!("workspace:{id}:navigation:pending_chat_admissions"),
        )?
        .map(|value| from_json("pending shared chat admission", &value))
        .transpose()?
        .unwrap_or_default(),
        pending_terminal_creations: metadata(
            connection,
            &format!("workspace:{id}:navigation:pending_terminal_creations"),
        )?
        .map(|value| from_json("pending terminal creation identities", &value))
        .transpose()?
        .unwrap_or_default(),
        workspace_model_identity: metadata(
            connection,
            &format!("workspace:{id}:navigation:workspace_model_identity"),
        )?
        .map(|value| from_json("workspace model identity", &value))
        .transpose()?
        .unwrap_or_default(),
        channels,
        active_channel,
        cards,
        updated_at_unix_ms: updated_at,
    }))
}

fn load_card_connection(
    connection: &Connection,
    id: CardId,
    current_boot: &BootId,
    proof: Option<&HostSessionProof>,
) -> Result<Option<CardState>> {
    let row = connection
        .query_row(
            "SELECT generation, title, width_fraction, existence_json, kind_tag, content_json
             FROM cards WHERE card_id = ?1",
            [id.to_string()],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, f64>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, Option<String>>(5)?,
                ))
            },
        )
        .optional()?;
    let Some((generation, title, width, existence, kind, content)) = row else {
        return Ok(None);
    };
    let existence = from_json("card existence", &existence)?;
    let archived = matches!(existence, Existence::Closed { .. }) && content.is_some();
    let kind = load_card_kind(
        connection,
        id,
        PersistedCardKind::parse(&kind)?,
        archived,
        content.as_deref(),
    )?;
    let kind = match kind {
        CardKind::Terminal(mut terminal) if !archived => {
            terminal.continuity =
                continuity_for_restore(terminal.continuity, &terminal.launch, current_boot, proof);
            CardKind::Terminal(terminal)
        }
        kind => kind,
    };
    Ok(Some(CardState {
        id,
        generation: i64_to_u64(generation, "card generation")?,
        title,
        width_fraction: width as f32,
        existence,
        kind,
    }))
}

fn load_card_kind(
    connection: &Connection,
    id: CardId,
    kind: PersistedCardKind,
    archived: bool,
    content: Option<&str>,
) -> Result<CardKind> {
    Ok(match kind {
        PersistedCardKind::Terminal => CardKind::Terminal(match content.filter(|_| archived) {
            Some(content) => from_json("archived terminal", content)?,
            None => load_terminal_record(connection, id)?,
        }),
        PersistedCardKind::Chat => {
            let session: crate::chat::Session = from_json(
                "chat card",
                content.ok_or_else(|| {
                    StoreError::corrupt_row(format!("chat card {id}"), "missing payload")
                })?,
            )?;
            if !session.has_valid_native_continuity() {
                return Err(StoreError::corrupt_row(
                    format!("chat card {id}"),
                    "invalid native continuity evidence",
                ));
            }
            CardKind::Chat(session)
        }
        PersistedCardKind::Browser => CardKind::Browser(load_browser(connection, id)?),
        PersistedCardKind::PullRequests => CardKind::PullRequests(from_json(
            "pull request card",
            content.ok_or_else(|| {
                StoreError::corrupt_row(format!("pull request card {id}"), "missing payload")
            })?,
        )?),
        PersistedCardKind::Repository => CardKind::Repository(from_json(
            "repository card",
            content.ok_or_else(|| {
                StoreError::corrupt_row(format!("repository card {id}"), "missing payload")
            })?,
        )?),
        PersistedCardKind::Settings => CardKind::Settings,
        PersistedCardKind::Accounts => CardKind::Accounts,
        PersistedCardKind::Automations => CardKind::Automations,
        PersistedCardKind::Work => CardKind::Work,
    })
}

fn load_terminal_record(connection: &Connection, card_id: CardId) -> Result<TerminalSession> {
    load_terminal_record_at_schema(connection, card_id, CURRENT_SCHEMA_VERSION)
}

// Read-only upgrade inspection must not run DDL against old window copies.
// Missing historical fields mean no recorded provenance, never new authority.
fn terminal_provenance_columns(version: u32) -> (&'static str, &'static str, &'static str) {
    (
        if version >= 5 {
            "r.recovery_origin"
        } else {
            "NULL"
        },
        if version >= 8 {
            "r.owned_codex_listener"
        } else {
            "NULL"
        },
        if version >= 11 {
            "r.predecessor"
        } else {
            "NULL"
        },
    )
}

fn load_terminal_record_at_schema(
    connection: &Connection,
    card_id: CardId,
    version: u32,
) -> Result<TerminalSession> {
    let (origin, listener, predecessor) = terminal_provenance_columns(version);
    // `.optional()` rather than `?`: a terminal card whose recipe row is gone
    // is a per-card restore failure the caller can report, not a raw
    // `QueryReturnedNoRows` that used to abort the whole workspace restore.
    let recipe = connection
        .query_row(
            &format!("SELECT r.terminal_id, r.recipe_json, r.continuity_json, r.resume_hint, {origin}, {listener}, {predecessor}
             FROM terminal_recipes r WHERE r.card_id = ?1"),
            [card_id.to_string()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                ))
            },
        )
        .optional()?;
    let Some((
        terminal_id,
        recipe_json,
        continuity_json,
        resume_hint,
        recovery_origin,
        owned_codex_listener,
        predecessor,
    )) = recipe
    else {
        return Err(StoreError::corrupt_row(
            format!("terminal card {card_id}"),
            "missing launch recipe",
        ));
    };
    let terminal_id: TerminalId = parse_id("terminal", &terminal_id)?;
    let launch = from_json("terminal recipe", &recipe_json)?;
    let continuity = from_json("terminal continuity", &continuity_json)?;
    let transcript_path = connection
        .query_row(
            "SELECT path_json FROM transcript_metadata WHERE terminal_id = ?1",
            [terminal_id.to_string()],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .map(|path| from_json("transcript path", &path))
        .transpose()?;

    let terminal = TerminalSession {
        owned_codex_listener: owned_codex_listener
            .map(|value| from_json("owned Codex listener", &value))
            .transpose()?,
        recovery_origin: recovery_origin
            .map(|id| parse_id("terminal recovery origin", &id))
            .transpose()?,
        predecessor: predecessor
            .map(|id| parse_id("terminal predecessor", &id))
            .transpose()?,
        id: terminal_id,
        launch,
        transcript_path,
        resume_hint,
        continuity,
    };
    if terminal.owned_codex_listener.is_some() && !terminal.owns_codex_listener() {
        return Err(StoreError::corrupt_row(
            format!("terminal card {card_id}"),
            "invalid owned listener evidence",
        ));
    }
    Ok(terminal)
}

fn continuity_for_restore(
    continuity: TerminalContinuity,
    recipe: &crate::model::LaunchRecipe,
    current_boot: &BootId,
    proof: Option<&HostSessionProof>,
) -> TerminalContinuity {
    match continuity {
        TerminalContinuity::Live {
            host_session_id,
            boot_id,
            host_incarnation,
        }
        | TerminalContinuity::DetachedSameBoot {
            host_session_id,
            boot_id,
            host_incarnation,
        } => {
            if &boot_id != current_boot {
                return TerminalContinuity::RelaunchAvailable {
                    recipe: recipe.clone(),
                    last_exit: None,
                };
            }
            let exact_match = proof.is_some_and(|proof| {
                proof.is_complete()
                    && proof.host_session_id == host_session_id
                    && proof.boot_id == boot_id
                    && proof.host_incarnation == host_incarnation
            });
            if exact_match {
                TerminalContinuity::Live {
                    host_session_id,
                    boot_id,
                    host_incarnation,
                }
            } else {
                TerminalContinuity::DetachedSameBoot {
                    host_session_id,
                    boot_id,
                    host_incarnation,
                }
            }
        }
        TerminalContinuity::RelaunchAvailable { last_exit, .. } => {
            TerminalContinuity::RelaunchAvailable {
                recipe: recipe.clone(),
                last_exit,
            }
        }
        other @ (TerminalContinuity::Exited { .. } | TerminalContinuity::Failed { .. }) => other,
    }
}

fn load_browser(connection: &Connection, card_id: CardId) -> Result<BrowserSession> {
    // Optional for the same reason as the terminal recipe: a missing payload
    // row is a diagnosable per-card failure, not a bare `QueryReturnedNoRows`.
    let row = connection
        .query_row(
            "SELECT browser_id, current_url, history_json, history_index, scroll_x, scroll_y,
                    fidelity
             FROM browser_restore WHERE card_id = ?1",
            [card_id.to_string()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, f64>(4)?,
                    row.get::<_, f64>(5)?,
                    row.get::<_, String>(6)?,
                ))
            },
        )
        .optional()?;
    let Some((browser_id, current_url, history_json, history_index, scroll_x, scroll_y, fidelity)) =
        row
    else {
        return Err(StoreError::corrupt_row(
            format!("browser card {card_id}"),
            "missing restore state",
        ));
    };
    let fidelity = match fidelity.as_str() {
        "history_and_scroll" => BrowserRestoreFidelity::HistoryAndScroll,
        "url_only" => BrowserRestoreFidelity::UrlOnly,
        other => {
            return Err(StoreError::corrupt_row(
                "browser restore fidelity",
                format!("invalid value `{other}`"),
            ));
        }
    };
    let mut history: Vec<url::Url> = from_json("browser history", &history_json)?;
    let mut history_index = i64_to_usize(history_index, "browser history index")?;
    // A vector written by a build that predates the cap is trimmed on the way
    // in, so an oversized history is reclaimed instead of carried forever.
    crate::model::trim_browser_history(&mut history, &mut history_index);
    let browser = BrowserSession {
        id: parse_id("browser", &browser_id)?,
        current_url: url::Url::parse(&current_url)
            .map_err(|error| StoreError::corrupt_row("browser URL", error))?,
        history,
        history_index,
        scroll_x,
        scroll_y,
        fidelity,
    };
    validate_browser_descriptor(&browser)
        .map_err(|error| StoreError::corrupt_row(format!("browser card {card_id}"), error))?;
    Ok(browser)
}

fn validate_browser_descriptor(browser: &BrowserSession) -> Result<()> {
    if browser.history.is_empty() {
        return Err(invalid_state!(
            "browser {} has empty durable history",
            browser.id
        ));
    }
    if browser.history_index >= browser.history.len() {
        return Err(invalid_state!(
            "browser {} history index {} exceeds history length {}",
            browser.id,
            browser.history_index,
            browser.history.len()
        ));
    }
    if !browser.scroll_x.is_finite() || !browser.scroll_y.is_finite() {
        return Err(invalid_state!(
            "browser {} has non-finite scroll coordinates",
            browser.id
        ));
    }
    Ok(())
}

fn card_kind(kind: &CardKind) -> PersistedCardKind {
    match kind {
        CardKind::Terminal(_) => PersistedCardKind::Terminal,
        CardKind::Chat(_) => PersistedCardKind::Chat,
        CardKind::Browser(_) => PersistedCardKind::Browser,
        CardKind::PullRequests(_) => PersistedCardKind::PullRequests,
        CardKind::Repository(_) => PersistedCardKind::Repository,
        CardKind::Settings => PersistedCardKind::Settings,
        CardKind::Accounts => PersistedCardKind::Accounts,
        CardKind::Automations => PersistedCardKind::Automations,
        CardKind::Work => PersistedCardKind::Work,
    }
}

/// Reads one stored generation. Takes a connection rather than a transaction so
/// the save path's checks and the rebase path's plain read share it; a
/// `Transaction` derefs to its `Connection`.
fn select_generation(connection: &Connection, sql: &'static str, id: &str) -> Result<Option<u64>> {
    connection
        .prepare_cached(sql)?
        .query_row([id], |row| row.get::<_, i64>(0))
        .optional()?
        .map(|value| i64_to_u64(value, "stored generation"))
        .transpose()
}

fn select_existence(
    transaction: &Transaction<'_>,
    sql: &'static str,
    id: &str,
) -> Result<Option<Existence>> {
    transaction
        .prepare_cached(sql)?
        .query_row([id], |row| row.get::<_, String>(0))
        .optional()?
        .map(|value| from_json("entity existence", &value))
        .transpose()
}

/// Refuses, with `refusal`, to reopen what storage holds closed.
fn reject_tombstone_resurrection(
    stored: Option<Existence>,
    incoming: &Existence,
    refusal: impl FnOnce() -> StoreError,
) -> Result<()> {
    if matches!(stored, Some(Existence::Closed { .. }))
        && !matches!(incoming, Existence::Closed { .. })
    {
        return Err(refusal());
    }
    Ok(())
}

fn check_generation(
    kind: &str,
    id: impl std::fmt::Display,
    expected: u64,
    actual: Option<u64>,
) -> Result<()> {
    let actual = actual.unwrap_or(0);
    if expected != actual {
        return Err(StoreError::StaleGeneration {
            entity: format!("{kind} {id}"),
            expected,
            actual,
        });
    }
    Ok(())
}

fn next_generation(expected: u64, kind: &'static str, id: impl std::fmt::Display) -> Result<u64> {
    expected.checked_add(1).ok_or_else(|| {
        StoreError::InvalidState(Violation::of_kind(
            "{kind} {id} exhausted its generation counter",
            kind,
            format!("{kind} {id} exhausted its generation counter"),
        ))
    })
}

fn metadata(connection: &Connection, key: &str) -> Result<Option<String>> {
    Ok(connection
        .prepare_cached("SELECT value FROM metadata WHERE key = ?1")?
        .query_row([key], |row| row.get(0))
        .optional()?)
}

/// Stores `value` under `key`. A value storage already holds is left alone,
/// so a flush that repeats the window's navigation dirties no page for it.
fn set_metadata(transaction: &Transaction<'_>, key: &str, value: &str) -> Result<()> {
    transaction
        .prepare_cached(
            "INSERT INTO metadata (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value
             WHERE value IS NOT excluded.value",
        )?
        .execute(params![key, value])?;
    Ok(())
}

/// Serializes a map in key order. A `HashMap` iterates in an order of its own,
/// so equal navigation would otherwise be stored as different bytes and the
/// unchanged-value check in [`set_metadata`] could never hold.
fn ordered_map_json<K: Ord + Serialize, V: Serialize>(map: &HashMap<K, V>) -> Result<String> {
    to_json(&map.iter().collect::<BTreeMap<_, _>>())
}

/// Serializes a set in order, for the reason [`ordered_map_json`] gives.
fn ordered_set_json<T: Ord + Serialize>(set: &HashSet<T>) -> Result<String> {
    to_json(&set.iter().collect::<BTreeSet<_>>())
}

fn to_json(value: &impl Serialize) -> Result<String> {
    Ok(serde_json::to_string(value)?)
}

fn from_json<T: DeserializeOwned>(kind: &str, value: &str) -> Result<T> {
    serde_json::from_str(value).map_err(|error| StoreError::corrupt_row(kind, error))
}

/// Decodes JSON read with [`column_bytes`].
fn from_json_bytes<T: DeserializeOwned>(kind: &str, value: &[u8]) -> Result<T> {
    serde_json::from_slice(value).map_err(|error| StoreError::corrupt_row(kind, error))
}

/// The bytes of a TEXT or BLOB column. SQLite does not check that TEXT is
/// UTF-8, so reading a column as `String` fails on a row that is not, and with
/// it the whole query. Read as bytes, the row is left for its own decode to
/// reject.
fn column_bytes(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<Vec<u8>> {
    let value = row.get_ref(index)?;
    value.as_bytes().map(<[u8]>::to_vec).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(index, value.data_type(), Box::new(error))
    })
}

fn parse_id<T>(kind: &'static str, value: &str) -> Result<T>
where
    T: FromStr<Err = uuid::Error>,
{
    value.parse().map_err(|source| StoreError::InvalidUuid {
        kind,
        value: value.to_owned(),
        source,
    })
}

fn now_unix_ms() -> i64 {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    i64::try_from(millis).unwrap_or(i64::MAX)
}

fn u64_to_i64(value: u64, kind: &'static str) -> Result<i64> {
    i64::try_from(value).map_err(|_| integer_out_of_range(kind))
}

fn usize_to_i64(value: usize, kind: &'static str) -> Result<i64> {
    i64::try_from(value).map_err(|_| integer_out_of_range(kind))
}

fn integer_out_of_range(kind: &'static str) -> StoreError {
    StoreError::InvalidState(Violation::of_kind(
        "{kind} exceeds SQLite INTEGER range",
        kind,
        format!("{kind} exceeds SQLite INTEGER range"),
    ))
}

fn i64_to_u64(value: i64, kind: &str) -> Result<u64> {
    u64::try_from(value).map_err(|_| StoreError::corrupt_row(kind, "negative stored value"))
}

fn i64_to_usize(value: i64, kind: &str) -> Result<usize> {
    usize::try_from(value)
        .map_err(|_| StoreError::corrupt_row(kind, "stored value outside supported range"))
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        fs,
        os::unix::fs::{PermissionsExt, symlink},
        path::PathBuf,
    };

    use tempfile::tempdir;
    use url::Url;

    use super::*;

    /// The refusal storage attributed to `card`: within a failed snapshot, or
    /// within one that committed the rest of the window around that card.
    fn card_refusal(result: Result<WorkspaceCommit>, card: CardId) -> StoreError {
        let refused = match result {
            Err(error) => Some(error),
            Ok(commit) => {
                assert_eq!(commit.refused.len(), 1, "{commit:?}");
                commit.refused.into_iter().next()
            }
        };
        match refused {
            Some(StoreError::Card {
                card: refused,
                error,
            }) if refused == card => *error,
            other => panic!("expected storage to refuse card {card}, got {other:?}"),
        }
    }
    use crate::model::{
        BrowserId, BrowserSession, CardState, HostIncarnation, HostSessionId, LaunchRecipe,
        TerminalSession,
    };

    fn boot(value: &str) -> BootId {
        BootId::new(value)
    }

    #[cfg(target_os = "linux")]
    const VISITOR_TEST: &str = "persistence::tests::another_process_visits_the_store";
    const VISITOR_ENV: &str = "CAGENTS_STORE_VISITOR_DATABASE";

    /// Run only as the child of `an_open_store_keeps_its_wal_from_other_processes`:
    /// another process - a second window, `sqlite3`, a backup - that opens the
    /// store read-write and closes it again.
    #[test]
    fn another_process_visits_the_store() {
        let Some(path) = std::env::var_os(VISITOR_ENV) else {
            return;
        };
        let path = PathBuf::from(path);
        let connection = Connection::open(&path).unwrap();
        let _: i64 = connection
            .query_row("SELECT count(*) FROM sqlite_master", [], |row| row.get(0))
            .unwrap();
        connection.close().unwrap();
        fs::write(sqlite_sidecar_path(&path, "-visited"), "visited").unwrap();
    }

    /// SQLite holds a store's POSIX locks for as long as the store is open,
    /// which is how a closing connection elsewhere knows it is not the last
    /// one and leaves the WAL alone. Opening the store must keep them: closing
    /// any descriptor of a file drops every POSIX lock the process holds on it.
    #[test]
    #[cfg(target_os = "linux")]
    fn an_open_store_keeps_its_wal_from_other_processes() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("visited.sqlite3");
        let store = StateStore::open(&path, boot("visited")).unwrap();
        store.save_window_view("before").unwrap();
        let wal = sqlite_sidecar_path(&path, "-wal");
        assert!(wal.exists());

        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", VISITOR_TEST, "--test-threads=1"])
            .env(VISITOR_ENV, &path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        // `--exact` matching nothing also exits zero.
        assert!(sqlite_sidecar_path(&path, "-visited").exists());

        // Taking itself for the last connection, the visitor would have
        // checkpointed the WAL and deleted it, and the store would go on
        // committing into a file nothing reads.
        assert!(wal.exists(), "the visitor deleted the open store's WAL");
        store.save_window_view("after").unwrap();
        let reader = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let view: String = reader
            .query_row(
                "SELECT value FROM metadata WHERE key = 'window_view_v1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(view, "after");
    }

    fn recipe() -> LaunchRecipe {
        LaunchRecipe {
            unset_environment: Default::default(),
            program: "/usr/bin/fish".into(),
            arguments: vec!["--login".into()],
            working_directory: PathBuf::from("/tmp/project"),
            environment: BTreeMap::from([("TERM".into(), "xterm-256color".into())]),
        }
    }

    fn workspace_with_terminal(boot_id: &BootId) -> WorkspaceState {
        let launch = recipe();
        let card_id = CardId::new();
        WorkspaceState {
            schema_version: 1,
            id: WorkspaceId::new(),
            generation: 0,
            existence: Existence::Open,
            cards: vec![CardState {
                id: card_id,
                generation: 0,
                title: "terminal".into(),
                width_fraction: 0.6,
                existence: Existence::Open,
                kind: CardKind::Terminal(TerminalSession {
                    owned_codex_listener: None,
                    recovery_origin: None,
                    predecessor: None,
                    id: TerminalId::new(),
                    launch: launch.clone(),
                    transcript_path: Some(PathBuf::from("/tmp/transcript")),
                    resume_hint: Some("provider-session".into()),
                    continuity: TerminalContinuity::Live {
                        host_session_id: HostSessionId::new("session-a"),
                        boot_id: boot_id.clone(),
                        host_incarnation: HostIncarnation::new("incarnation-a"),
                    },
                }),
            }]
            .into(),
            focused: Some(card_id),
            active_worktree: None,
            worktree_focus: HashMap::new(),
            project_order: Vec::new(),
            channels: Vec::new(),
            active_channel: None,
            card_scopes: Default::default(),
            chat_drafts: HashMap::new(),
            chat_draft_attachments: HashMap::new(),
            chat_draft_deliveries: HashMap::new(),
            chat_draft_models: HashMap::new(),
            chat_waiting_messages: HashMap::new(),
            chat_update_held: HashMap::new(),
            kept_chat_drafts: HashMap::new(),
            returned_chat_queues: Default::default(),
            stopping_chats: Vec::new(),
            pending_chat_close_acknowledgements: Default::default(),
            pending_chat_pane_removals: Default::default(),
            pending_pane_closes: Default::default(),
            agent_updates: BTreeMap::new(),
            workspace_history: Vec::new(),
            repository_navigation: HashMap::new(),
            workspace_model_identity: None,
            local_only_cards: HashSet::new(),
            pending_chat_admissions: Default::default(),
            pending_terminal_creations: HashSet::new(),
        }
    }

    const RETAINED_UI_DRAFT: &str = "Unsent λ thought\n  café — preserve spacing  ";

    fn retained_ui_format_workspace() -> (WorkspaceState, HostSessionProof) {
        let boot_id = boot("retained-ui-format-boot");
        let proof = HostSessionProof {
            host_session_id: "retained-ui-format-host".into(),
            boot_id: boot_id.clone(),
            host_incarnation: "retained-ui-format-incarnation".into(),
        };
        let mut state = workspace_with_terminal(&boot_id);
        state.id = "10000000-0000-4000-8000-000000000001".parse().unwrap();
        state.cards[0].id = "20000000-0000-4000-8000-000000000001".parse().unwrap();
        state.cards[0].title = "Unrelated shell".into();
        let CardKind::Terminal(terminal) = &mut state.cards[0].kind else {
            unreachable!()
        };
        terminal.id = "30000000-0000-4000-8000-000000000001".parse().unwrap();
        terminal.continuity = TerminalContinuity::Live {
            host_session_id: proof.host_session_id.clone(),
            boot_id: proof.boot_id.clone(),
            host_incarnation: proof.host_incarnation.clone(),
        };
        let mut retained = state.cards[0].clone();
        retained.id = "20000000-0000-4000-8000-000000000002".parse().unwrap();
        retained.title = "Retained Claude with unsent draft".into();
        retained.kind = CardKind::Chat(crate::chat::Session {
            id: "30000000-0000-4000-8000-000000000002".parse().unwrap(),
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Claude,
                recipe: LaunchRecipe {
                    program: "claude".into(),
                    arguments: vec!["--model".into(), "fixture-model".into()],
                    working_directory: "/private/retained-fixture".into(),
                    environment: BTreeMap::from([(
                        "CLAUDE_CONFIG_DIR".into(),
                        "/private/retained-account".into(),
                    )]),
                    unset_environment: ["ANTHROPIC_API_KEY".into()].into(),
                },
                session_id: Some("40000000-0000-4000-8000-000000000002".into()),
                draft_model: None,
            },
            proof: Some(proof.clone()),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 },
        });
        let mut ordinary = retained.clone();
        ordinary.id = "20000000-0000-4000-8000-000000000003".parse().unwrap();
        ordinary.title = "Ordinary Codex conversation".into();
        let CardKind::Chat(chat) = &mut ordinary.kind else {
            unreachable!()
        };
        chat.id = "30000000-0000-4000-8000-000000000003".parse().unwrap();
        chat.launch.provider = crate::agent::Provider::Codex;
        chat.launch.recipe.program = "codex".into();
        chat.launch.recipe.arguments = vec!["--remote".into(), "unix://fixture".into()];
        chat.launch.recipe.environment =
            BTreeMap::from([("CODEX_HOME".into(), "/private/codex-account".into())]);
        chat.launch.recipe.unset_environment.clear();
        chat.launch.session_id = Some("40000000-0000-4000-8000-000000000003".into());
        chat.native_continuity = crate::chat::NativeContinuity::ReconnectOnly;
        let mut browser = retained.clone();
        browser.id = "20000000-0000-4000-8000-000000000004".parse().unwrap();
        browser.title = "Saved browser".into();
        browser.kind = CardKind::Browser(BrowserSession {
            id: "50000000-0000-4000-8000-000000000004".parse().unwrap(),
            current_url: Url::parse("https://example.org/retained-fixture").unwrap(),
            history: vec![
                Url::parse("https://example.org/").unwrap(),
                Url::parse("https://example.org/retained-fixture").unwrap(),
            ],
            history_index: 1,
            scroll_x: 3.0,
            scroll_y: 127.0,
            fidelity: BrowserRestoreFidelity::HistoryAndScroll,
        });
        state.focused = Some(retained.id);
        state
            .chat_drafts
            .insert(retained.id, RETAINED_UI_DRAFT.into());
        state
            .chat_drafts
            .insert(ordinary.id, "ordinary draft".into());
        state.cards.extend([retained, ordinary, browser]);
        (state, proof)
    }

    fn write_retained_ui_fixture(path: &Path) -> (WorkspaceState, HostSessionProof) {
        let (state, proof) = retained_ui_format_workspace();
        let store = StateStore::open(path, proof.boot_id.clone()).unwrap();
        SaveLane::default().save(&store, &state).unwrap();
        store.save_window_view("unrelated-window-view-λ").unwrap();
        store
            .save_dismissed_update("unrelated-update-marker")
            .unwrap();
        assert_eq!(store.schema_version().unwrap(), CURRENT_SCHEMA_VERSION);
        store.shutdown().unwrap();
        drop(store);
        assert_eq!(
            fs::metadata(sqlite_sidecar_path(path, "-wal"))
                .map(|file| file.len())
                .unwrap_or(0),
            0
        );
        (state, proof)
    }

    fn assert_retained_ui_fixture(
        store: &StateStore,
        state: &WorkspaceState,
        proof: &HostSessionProof,
    ) {
        let restored = store
            .load_workspace_restored(state.id, Some(proof))
            .unwrap()
            .unwrap();
        assert!(restored.warnings.is_empty(), "{:?}", restored.warnings);
        assert_eq!(
            restored
                .state
                .cards
                .iter()
                .map(|card| card.id)
                .collect::<Vec<_>>(),
            state.cards.iter().map(|card| card.id).collect::<Vec<_>>()
        );
        for (before, after) in state.cards.iter().zip(&restored.state.cards) {
            assert_eq!(after.kind, before.kind);
            assert_eq!(after.title, before.title);
            assert_eq!(after.existence, before.existence);
        }
        assert_eq!(restored.state.chat_drafts, state.chat_drafts);
        assert_eq!(
            store.load_window_view().unwrap().as_deref(),
            Some("unrelated-window-view-λ")
        );
        assert_eq!(
            store.load_dismissed_update().unwrap().as_deref(),
            Some("unrelated-update-marker")
        );
    }

    #[test]
    fn retained_ui_format_normal_writer_reopens_and_exports_only_when_requested() {
        use sha2::{Digest, Sha256};
        use std::os::unix::fs::DirBuilderExt;
        let temporary = tempdir().unwrap();
        let export = std::env::var_os("CAGENTS_TEST_RETAINED_UI_EXPORT_DIR").map(PathBuf::from);
        let root = export.as_deref().unwrap_or(temporary.path());
        let head = export.as_ref().map(|_| {
            assert!(
                root.is_absolute(),
                "fixture export requires an absolute private path"
            );
            let head = std::env::var("CAGENTS_TEST_RETAINED_UI_PRODUCER_HEAD")
                .expect("fixture export requires a full producer head pinned by the runner");
            assert!(
                head.len() == 40 && head.bytes().all(|byte| byte.is_ascii_hexdigit()),
                "full producer head required"
            );
            fs::DirBuilder::new().mode(0o700).create(root).expect(
                "fixture export must own a new directory; existing artifacts are never overwritten",
            );
            head
        });
        let path = root.join("state.sqlite3");
        let (state, proof) = write_retained_ui_fixture(&path);
        let reopened = StateStore::open(&path, proof.boot_id.clone()).unwrap();
        assert_retained_ui_fixture(&reopened, &state, &proof);
        reopened.shutdown().unwrap();
        drop(reopened);
        if let Some(head) = head {
            assert_eq!(
                fs::metadata(sqlite_sidecar_path(&path, "-wal"))
                    .map(|file| file.len())
                    .unwrap_or(0),
                0
            );
            let digest = format!("{:x}", Sha256::digest(fs::read(&path).unwrap()));
            let manifest = serde_json::json!({
                "head": head, "schema_version": CURRENT_SCHEMA_VERSION,
                "producer_version": crate::version(),
                "boot_id": proof.boot_id, "workspace_id": state.id,
                "retained_card_id": state.cards[1].id, "ordinary_card_id": state.cards[2].id,
                "retained_draft": RETAINED_UI_DRAFT,
                "card_order": state.cards.iter().map(|card| card.id).collect::<Vec<_>>(),
                "sha256": digest,
            });
            let manifest_path = root.join("manifest.json");
            let mut output = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&manifest_path)
                .unwrap();
            use std::io::Write;
            output
                .write_all(&serde_json::to_vec_pretty(&manifest).unwrap())
                .unwrap();
            output.sync_all().unwrap();
            drop(output);
            fs::set_permissions(&path, fs::Permissions::from_mode(0o400)).unwrap();
            fs::set_permissions(&manifest_path, fs::Permissions::from_mode(0o400)).unwrap();
            File::open(root).unwrap().sync_all().unwrap();
            fs::set_permissions(root, fs::Permissions::from_mode(0o500)).unwrap();
        }
    }

    fn logical_ui_rows(connection: &Connection) -> BTreeMap<String, Vec<Vec<String>>> {
        let tables = connection.prepare("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name").unwrap().query_map([], |row| row.get::<_, String>(0)).unwrap().collect::<std::result::Result<Vec<_>, _>>().unwrap();
        let mut result = BTreeMap::new();
        for table in tables {
            let quoted = table.replace('"', "\"\"");
            let mut statement = connection
                .prepare(&format!("SELECT * FROM \"{quoted}\""))
                .unwrap();
            let columns = statement.column_count();
            let mut rows = statement
                .query_map([], |row| {
                    (0..columns)
                        .map(|column| row.get_ref(column).map(|value| format!("{value:?}")))
                        .collect::<std::result::Result<Vec<_>, _>>()
                })
                .unwrap()
                .collect::<std::result::Result<Vec<_>, _>>()
                .unwrap();
            rows.sort();
            result.insert(table, rows);
        }
        result
    }

    #[test]
    fn synthetic_v11_layout_migration_is_format_only_and_preserves_rows() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("state.sqlite3");
        write_retained_ui_fixture(&path);
        let mut connection = Connection::open(&path).unwrap();
        configure_connection(&connection, DEFAULT_BUSY_TIMEOUT).unwrap();
        // Synthetic layout test only. Exported before/after compatibility
        // fixtures above always use actual normal-writer schema admission.
        connection
            .execute_batch("DROP TABLE returned_chat_queues")
            .unwrap();
        connection.pragma_update(None, "user_version", 11).unwrap();
        let mut before = logical_ui_rows(&connection);
        before.insert("returned_chat_queues".into(), Vec::new());
        let schema = connection.query_row("SELECT group_concat(sql, char(10)) FROM (SELECT sql FROM sqlite_master WHERE sql IS NOT NULL AND name != 'returned_chat_queues' ORDER BY type,name)", [], |row| row.get::<_, String>(0)).unwrap();
        migrate(&mut connection).unwrap();
        assert_eq!(
            connection
                .pragma_query_value::<u32, _>(None, "user_version", |row| row.get(0))
                .unwrap(),
            CURRENT_SCHEMA_VERSION
        );
        assert_eq!(logical_ui_rows(&connection), before);
        assert_eq!(connection.query_row("SELECT group_concat(sql, char(10)) FROM (SELECT sql FROM sqlite_master WHERE sql IS NOT NULL AND name != 'returned_chat_queues' ORDER BY type,name)", [], |row| row.get::<_, String>(0)).unwrap(), schema);
    }

    #[test]
    fn future_ui_format_refuses_before_startup_reconciliation() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("state.sqlite3");
        write_retained_ui_fixture(&path);
        let connection = Connection::open(&path).unwrap();
        connection
            .pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION + 1)
            .unwrap();
        let before = logical_ui_rows(&connection);
        drop(connection);
        assert!(
            matches!(StateStore::open(&path, boot("different-boot")), Err(StoreError::UnsupportedSchema { found, supported }) if found == CURRENT_SCHEMA_VERSION + 1 && supported == CURRENT_SCHEMA_VERSION)
        );
        let connection = Connection::open_with_flags(
            crate::secure_file::sqlite_path(&path),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .unwrap();
        assert_eq!(
            logical_ui_rows(&connection),
            before,
            "refusal precedes logical recovery/load/write effects; SQLite setup may still touch files"
        );
    }

    #[test]
    fn explicit_pending_terminal_creation_survives_store_restore() {
        let directory = tempdir().unwrap();
        let boot_id = boot("pending-creation");
        let store =
            StateStore::open(directory.path().join("state.sqlite3"), boot_id.clone()).unwrap();
        let mut state = workspace_with_terminal(&boot_id);
        let id = state.cards[0].id;
        state.pending_terminal_creations.insert(id);
        state.card_scopes.insert(id, PathBuf::from("/repo"));
        let mut lane = SaveLane::default();
        lane.save(&store, &state).unwrap();
        let restored = store.load_workspace(state.id, None).unwrap().unwrap();
        assert_eq!(restored.pending_terminal_creations, HashSet::from([id]));
        let (CardKind::Terminal(before), CardKind::Terminal(after)) =
            (&state.cards[0].kind, &restored.cards[0].kind)
        else {
            panic!()
        };
        assert_eq!(after.id, before.id);
        assert_eq!(after.launch, before.launch);
        assert_eq!(restored.card_scopes, state.card_scopes);
    }

    #[test]
    fn closed_terminal_owner_repair_is_narrow_cas_and_idempotent() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("state.sqlite3");
        let boot_id = boot("closed-adoption");
        let store = StateStore::open(&path, boot_id.clone()).unwrap();
        let mut state = workspace_with_terminal(&boot_id);
        let alias = state.cards[0].id;
        let mut canonical = state.cards[0].clone();
        canonical.id = CardId::new();
        let CardKind::Terminal(session) = &canonical.kind else {
            panic!()
        };
        let terminal = session.id;
        let mut lane = SaveLane::default();
        lane.save(&store, &state).unwrap();
        assert!(
            StateStore::repair_closed_terminal_pane_owner(
                &path,
                &boot_id,
                state.id,
                &canonical,
                SnapshotBase {
                    workspace: lane.workspace,
                    cards: &lane.cards
                }
            )
            .is_err()
        );
        state.cards[0].existence = Existence::Closed {
            tombstone: Tombstone {
                operation_id: None,
                closed_at_unix_ms: 123,
                reason: Some("closed by user".into()),
            },
        };
        state.focused = None;
        state.chat_drafts.insert(alias, "historical draft".into());
        state
            .chat_drafts
            .insert(canonical.id, "unsaved canonical draft".into());
        state.pending_terminal_creations.insert(CardId::new());
        lane.save(&store, &state).unwrap();
        assert_eq!(
            store
                .closed_terminal_pane_adoption(&state, canonical.id, terminal)
                .unwrap(),
            Some(TerminalPaneAdoption {
                alias,
                canonical: canonical.id,
                terminal
            })
        );
        assert!(
            StateStore::repair_closed_terminal_pane_owner(
                &path,
                &boot("other"),
                state.id,
                &canonical,
                SnapshotBase {
                    workspace: lane.workspace,
                    cards: &lane.cards
                }
            )
            .is_err()
        );
        assert!(
            StateStore::repair_closed_terminal_pane_owner(
                &path,
                &boot_id,
                state.id,
                &canonical,
                SnapshotBase {
                    workspace: lane.workspace - 1,
                    cards: &lane.cards
                }
            )
            .is_err()
        );
        let mut conflicting = canonical.clone();
        let CardKind::Terminal(conflict) = &mut conflicting.kind else {
            panic!()
        };
        conflict.launch.program = "/unrelated".into();
        assert!(
            StateStore::repair_closed_terminal_pane_owner(
                &path,
                &boot_id,
                state.id,
                &conflicting,
                SnapshotBase {
                    workspace: lane.workspace,
                    cards: &lane.cards
                }
            )
            .is_err()
        );
        let mut unrelated = workspace_with_terminal(&boot_id);
        unrelated.cards[0].id = canonical.id;
        unrelated.focused = Some(canonical.id);
        let mut unrelated_lane = SaveLane::default();
        unrelated_lane.save(&store, &unrelated).unwrap();
        assert!(
            StateStore::repair_closed_terminal_pane_owner(
                &path,
                &boot_id,
                state.id,
                &canonical,
                SnapshotBase {
                    workspace: lane.workspace,
                    cards: &lane.cards
                }
            )
            .is_err()
        );
        // Use a fresh canonical id after proving a foreign target stays untouched.
        assert_eq!(
            store.stored_generations(unrelated.id).unwrap().workspace,
            unrelated_lane.workspace
        );
        canonical.id = CardId::new();
        let CardKind::Terminal(session) = &canonical.kind else {
            panic!()
        };
        let before_metadata: Vec<(String, String)> = {
            let inner = store.lock_inner().unwrap();
            inner
                .connection
                .prepare("SELECT key,value FROM metadata ORDER BY key")
                .unwrap()
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .collect::<std::result::Result<_, _>>()
                .unwrap()
        };
        let mut stale_cards = lane.cards.clone();
        stale_cards.insert(alias, 0);
        assert!(
            StateStore::repair_closed_terminal_pane_owner(
                &path,
                &boot_id,
                state.id,
                &canonical,
                SnapshotBase {
                    workspace: lane.workspace,
                    cards: &stale_cards
                }
            )
            .is_err()
        );
        assert_eq!(
            store.stored_generations(state.id).unwrap().workspace,
            lane.workspace
        );
        let commit = StateStore::repair_closed_terminal_pane_owner(
            &path,
            &boot_id,
            state.id,
            &canonical,
            SnapshotBase {
                workspace: lane.workspace,
                cards: &lane.cards,
            },
        )
        .unwrap()
        .unwrap();
        let archived = store.load_card(alias, None).unwrap().unwrap();
        assert_eq!(archived.existence, state.cards[0].existence);
        assert_eq!(archived.kind, state.cards[0].kind);
        let inner = store.lock_inner().unwrap();
        assert_eq!(
            load_terminal_record(&inner.connection, canonical.id).unwrap(),
            *session
        );
        let after_metadata: Vec<(String, String)> = inner
            .connection
            .prepare("SELECT key,value FROM metadata ORDER BY key")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        assert_eq!(after_metadata, before_metadata);
        drop(inner);
        assert!(
            StateStore::repair_closed_terminal_pane_owner(
                &path,
                &boot_id,
                state.id,
                &canonical,
                SnapshotBase {
                    workspace: commit.generation,
                    cards: &commit.card_generations
                }
            )
            .unwrap()
            .is_none()
        );
        assert_eq!(
            store
                .closed_terminal_pane_adoption(&state, canonical.id, terminal)
                .unwrap(),
            None
        );
        assert_eq!(
            store.stored_generations(state.id).unwrap().workspace,
            commit.generation
        );
    }

    #[test]
    fn closed_terminal_offline_recipe_repair_requires_reviewed_source_and_preserves_history() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("state.sqlite3");
        let boot_id = boot("offline-recipe");
        let store = StateStore::open(&path, boot_id.clone()).unwrap();
        let mut state = workspace_with_terminal(&boot_id);
        let alias = state.cards[0].id;
        let CardKind::Terminal(source) = state.cards[0].kind.clone() else {
            panic!()
        };
        state.cards[0].existence = Existence::Closed {
            tombstone: Tombstone {
                operation_id: None,
                closed_at_unix_ms: 123,
                reason: Some("closed by user".into()),
            },
        };
        state.focused = None;
        let mut lane = SaveLane::default();
        lane.save(&store, &state).unwrap();
        let mut canonical = state.cards[0].clone();
        canonical.id = CardId::new();
        canonical.existence = Existence::Open;
        let CardKind::Terminal(target) = &mut canonical.kind else {
            panic!()
        };
        target.launch.program = "omp".into();
        target.launch.arguments = vec!["--resume".into(), "exact-thread".into()];
        target.continuity = TerminalContinuity::RelaunchAvailable {
            recipe: target.launch.clone(),
            last_exit: None,
        };
        let base = SnapshotBase {
            workspace: lane.workspace,
            cards: &lane.cards,
        };
        assert!(
            StateStore::repair_closed_terminal_pane_owner(
                &path, &boot_id, state.id, &canonical, base
            )
            .is_err()
        );
        let mut wrong_source = source.launch.clone();
        wrong_source.arguments.push("unreviewed".into());
        assert!(
            StateStore::repair_closed_terminal_pane_owner_with_offline_recipe(
                &path,
                &boot_id,
                state.id,
                &canonical,
                base,
                &wrong_source
            )
            .is_err()
        );
        let mut wrong_directory = canonical.clone();
        let CardKind::Terminal(target) = &mut wrong_directory.kind else {
            panic!()
        };
        target.launch.working_directory = "/different".into();
        target.continuity = TerminalContinuity::RelaunchAvailable {
            recipe: target.launch.clone(),
            last_exit: None,
        };
        assert!(
            StateStore::repair_closed_terminal_pane_owner_with_offline_recipe(
                &path,
                &boot_id,
                state.id,
                &wrong_directory,
                base,
                &source.launch
            )
            .is_err()
        );
        let mut current = canonical.clone();
        let CardKind::Terminal(target) = &mut current.kind else {
            panic!()
        };
        target.continuity = source.continuity.clone();
        assert!(
            StateStore::repair_closed_terminal_pane_owner_with_offline_recipe(
                &path,
                &boot_id,
                state.id,
                &current,
                base,
                &source.launch
            )
            .is_err()
        );
        StateStore::repair_closed_terminal_pane_owner_with_offline_recipe(
            &path,
            &boot_id,
            state.id,
            &canonical,
            base,
            &source.launch,
        )
        .unwrap()
        .unwrap();
        let archived = store.load_card(alias, None).unwrap().unwrap();
        assert_eq!(archived.kind, CardKind::Terminal(source));
        assert_eq!(archived.existence, state.cards[0].existence);
        let inner = store.lock_inner().unwrap();
        let CardKind::Terminal(target) = &canonical.kind else {
            panic!()
        };
        assert_eq!(
            load_terminal_record(&inner.connection, canonical.id).unwrap(),
            *target
        );
    }

    #[test]
    fn closed_terminal_admission_selects_actual_owner_among_archives() {
        let directory = tempdir().unwrap();
        let boot_id = boot("historical-aliases");
        let store =
            StateStore::open(directory.path().join("state.sqlite3"), boot_id.clone()).unwrap();
        let mut state = workspace_with_terminal(&boot_id);
        let first = state.cards[0].id;
        let CardKind::Terminal(session) = &state.cards[0].kind else {
            panic!()
        };
        let terminal = session.id;
        let mut lane = SaveLane::default();
        lane.save(&store, &state).unwrap();
        let mut second = state.cards[0].clone();
        second.id = CardId::new();
        state.cards[0].existence = Existence::Closed {
            tombstone: Tombstone {
                operation_id: None,
                closed_at_unix_ms: 1,
                reason: Some("old alias".into()),
            },
        };
        state.cards.push(second.clone());
        state.focused = Some(second.id);
        let commit = store
            .save_workspace_with_terminal_adoptions(
                &state,
                SnapshotBase {
                    workspace: lane.workspace,
                    cards: &lane.cards,
                },
                &[TerminalPaneAdoption {
                    alias: first,
                    canonical: second.id,
                    terminal,
                }],
            )
            .unwrap();
        lane.workspace = commit.generation;
        lane.cards = commit.card_generations;
        state.cards[1].existence = Existence::Closed {
            tombstone: Tombstone {
                operation_id: None,
                closed_at_unix_ms: 2,
                reason: Some("closed by user".into()),
            },
        };
        state.focused = None;
        lane.save(&store, &state).unwrap();
        let canonical = CardId::new();
        assert_eq!(
            store
                .closed_terminal_pane_adoption(&state, canonical, terminal)
                .unwrap(),
            Some(TerminalPaneAdoption {
                alias: second.id,
                canonical,
                terminal
            })
        );
        state.cards[1].existence = Existence::Open;
        assert_eq!(
            store
                .closed_terminal_pane_adoption(&state, canonical, terminal)
                .unwrap(),
            None
        );
        state.cards[1].existence = Existence::Closed {
            tombstone: Tombstone {
                operation_id: None,
                closed_at_unix_ms: 999,
                reason: Some("changed local closure".into()),
            },
        };
        assert_eq!(
            store
                .closed_terminal_pane_adoption(&state, canonical, terminal)
                .unwrap(),
            None
        );

        // The writer resolves the actual second owner, not the first matching archive.
        state.cards[1].existence = store.load_card(second.id, None).unwrap().unwrap().existence;
        let mut target = second.clone();
        target.id = canonical;
        state.cards.push(target);
        state.focused = Some(canonical);
        store
            .save_workspace_with_terminal_panes(
                &state,
                SnapshotBase {
                    workspace: lane.workspace,
                    cards: &lane.cards,
                },
                &[],
                &[TerminalPaneRestoration {
                    canonical,
                    terminal,
                }],
            )
            .unwrap();
        assert!(
            !store
                .load_card(first, None)
                .unwrap()
                .unwrap()
                .existence
                .is_open()
        );
        assert!(
            !store
                .load_card(second.id, None)
                .unwrap()
                .unwrap()
                .existence
                .is_open()
        );
        let inner = store.lock_inner().unwrap();
        let owner: String = inner
            .connection
            .query_row(
                "SELECT card_id FROM terminal_recipes WHERE terminal_id=?1",
                [terminal.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(owner, canonical.to_string());
    }

    /// A terminal ownership transfer commits with its own two panes or not at
    /// all, but another pane storage refuses is set aside as in any snapshot.
    /// Refusing the window for it left every other pane unsaved, and every
    /// new conversation in the window unable to start, for as long as that
    /// one pane stayed as it was.
    #[test]
    fn an_ownership_transfer_saves_the_window_around_a_refused_bystander() {
        let directory = tempdir().unwrap();
        let boot_id = boot("adoption");
        let store =
            StateStore::open(directory.path().join("state.sqlite3"), boot_id.clone()).unwrap();
        let mut state = workspace_with_terminal(&boot_id);
        let mut bystander = state.cards[0].clone();
        bystander.id = CardId::new();
        bystander.title = "agy".into();
        let CardKind::Terminal(agent) = &mut bystander.kind else {
            unreachable!()
        };
        agent.id = TerminalId::new();
        let agent = agent.clone();
        state.cards.push(bystander.clone());
        let mut lane = SaveLane::default();
        lane.save(&store, &state).unwrap();
        let stored_bystander = store.load_card(bystander.id, None).unwrap().unwrap().kind;

        let alias = state.cards[0].id;
        let CardKind::Terminal(session) = state.cards[0].kind.clone() else {
            unreachable!()
        };
        let canonical = CardId::new();
        let mut pane = state.cards[0].clone();
        pane.id = canonical;
        state.cards[0].existence = Existence::Closed {
            tombstone: Tombstone {
                operation_id: None,
                closed_at_unix_ms: 1,
                reason: Some("adopted".into()),
            },
        };
        state.cards.push(pane);
        state.focused = Some(canonical);
        state.chat_drafts.insert(canonical, "first message".into());
        // The bystander switched to a chat that names no conversation, which
        // storage refuses as a conversion of its terminal.
        state.cards[1].kind = CardKind::Chat(crate::chat::Session {
            native_continuity: Default::default(),
            owned_codex_listener: None,
            id: agent.id,
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Antigravity,
                recipe: agent.launch.clone(),
                session_id: None,
                draft_model: None,
            },
            proof: None,
            terminal: Some(Box::new(agent.clone())),
        });
        let adoption = TerminalPaneAdoption {
            alias,
            canonical,
            terminal: session.id,
        };
        let commit = store.save_workspace_with_terminal_adoptions(
            &state,
            SnapshotBase {
                workspace: lane.workspace,
                cards: &lane.cards,
            },
            &[adoption],
        );
        let refusal = card_refusal(commit, bystander.id);
        assert!(
            refusal
                .to_string()
                .contains("invalid chat/terminal conversion"),
            "{refusal}"
        );

        // The transfer and the rest of the window landed; the bystander kept
        // what storage held for it.
        let owner: String = store
            .lock_inner()
            .unwrap()
            .connection
            .query_row(
                "SELECT card_id FROM terminal_recipes WHERE terminal_id=?1",
                [session.id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(owner, canonical.to_string());
        let restored = store.load_workspace(state.id, None).unwrap().unwrap();
        assert_eq!(restored.focused, Some(canonical));
        assert_eq!(
            restored.chat_drafts.get(&canonical).map(String::as_str),
            Some("first message")
        );
        assert_eq!(
            store.load_card(bystander.id, None).unwrap().unwrap().kind,
            stored_bystander
        );
    }

    /// The panes an ownership transfer moves commit together: when storage
    /// refuses the canonical pane, the transfer and the rest of the window
    /// are refused with it rather than committing an owner whose pane still
    /// holds another terminal.
    #[test]
    fn an_ownership_transfer_is_refused_with_its_canonical_pane() {
        let directory = tempdir().unwrap();
        let boot_id = boot("adoption");
        let store =
            StateStore::open(directory.path().join("state.sqlite3"), boot_id.clone()).unwrap();
        let mut state = workspace_with_terminal(&boot_id);
        let alias = state.cards[0].id;
        let CardKind::Terminal(session) = state.cards[0].kind.clone() else {
            unreachable!()
        };
        // The canonical pane is already stored as a chat, which storage
        // refuses to turn into a terminal it never ran.
        let mut pane = state.cards[0].clone();
        pane.id = CardId::new();
        pane.kind = CardKind::Chat(crate::chat::Session {
            native_continuity: Default::default(),
            owned_codex_listener: None,
            id: TerminalId::new(),
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Claude,
                recipe: crate::model::LaunchRecipe {
                    program: "claude".into(),
                    arguments: Vec::new(),
                    ..session.launch.clone()
                },
                session_id: None,
                draft_model: None,
            },
            proof: None,
            terminal: None,
        });
        let canonical = pane.id;
        state.cards.push(pane);
        let mut lane = SaveLane::default();
        lane.save(&store, &state).unwrap();

        state.cards[0].existence = Existence::Closed {
            tombstone: Tombstone {
                operation_id: None,
                closed_at_unix_ms: 1,
                reason: Some("adopted".into()),
            },
        };
        state.cards[1].kind = CardKind::Terminal(session.clone());
        state.focused = Some(canonical);
        let adoption = TerminalPaneAdoption {
            alias,
            canonical,
            terminal: session.id,
        };
        let refused = store
            .save_workspace_with_terminal_adoptions(
                &state,
                SnapshotBase {
                    workspace: lane.workspace,
                    cards: &lane.cards,
                },
                &[adoption],
            )
            .unwrap_err();
        assert!(
            matches!(&refused, StoreError::Card { card, .. } if *card == canonical),
            "{refused:?}"
        );
        let owner: String = store
            .lock_inner()
            .unwrap()
            .connection
            .query_row(
                "SELECT card_id FROM terminal_recipes WHERE terminal_id=?1",
                [session.id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(owner, alias.to_string());
        assert!(
            store
                .load_card(alias, None)
                .unwrap()
                .unwrap()
                .existence
                .is_open()
        );
    }

    /// A restoration whose pane no longer holds its terminal has nothing left
    /// to restore. The window saves without it rather than being refused.
    #[test]
    fn a_restoration_its_pane_no_longer_holds_does_not_refuse_the_window() {
        let directory = tempdir().unwrap();
        let boot_id = boot("restoration");
        let store =
            StateStore::open(directory.path().join("state.sqlite3"), boot_id.clone()).unwrap();
        let mut state = workspace_with_terminal(&boot_id);
        let mut lane = SaveLane::default();
        lane.save(&store, &state).unwrap();
        let card = state.cards[0].id;
        state.chat_drafts.insert(card, "kept".into());
        let commit = store
            .save_workspace_with_terminal_panes(
                &state,
                SnapshotBase {
                    workspace: lane.workspace,
                    cards: &lane.cards,
                },
                &[],
                &[TerminalPaneRestoration {
                    canonical: card,
                    terminal: TerminalId::new(),
                }],
            )
            .unwrap();
        assert!(commit.refused.is_empty(), "{commit:?}");
        let restored = store.load_workspace(state.id, None).unwrap().unwrap();
        assert_eq!(
            restored.chat_drafts.get(&card).map(String::as_str),
            Some("kept")
        );
    }

    #[test]
    fn canonical_terminal_adoption_is_atomic_and_preserves_history() {
        let directory = tempdir().unwrap();
        let boot_id = boot("adoption");
        let store =
            StateStore::open(directory.path().join("state.sqlite3"), boot_id.clone()).unwrap();
        let mut state = workspace_with_terminal(&boot_id);
        let mut lane = SaveLane::default();
        lane.save(&store, &state).unwrap();
        let alias = state.cards[0].id;
        let CardKind::Terminal(session) = state.cards[0].kind.clone() else {
            panic!()
        };
        let canonical = CardId::new();
        let mut pane = state.cards[0].clone();
        pane.id = canonical;
        state.cards[0].existence = Existence::Closed {
            tombstone: Tombstone {
                operation_id: None,
                closed_at_unix_ms: 1,
                reason: Some("adopted".into()),
            },
        };
        state.cards.push(pane);
        state.focused = Some(canonical);
        state.chat_drafts.insert(canonical, "draft".into());
        let adoption = TerminalPaneAdoption {
            alias,
            canonical,
            terminal: session.id,
        };
        assert!(
            store
                .save_workspace(
                    &state,
                    SnapshotBase {
                        workspace: lane.workspace,
                        cards: &lane.cards
                    }
                )
                .is_err()
        );
        let stale = store.save_workspace_with_terminal_adoptions(
            &state,
            SnapshotBase {
                workspace: 0,
                cards: &lane.cards,
            },
            &[adoption],
        );
        assert!(stale.is_err());
        assert!(
            store
                .load_card(alias, None)
                .unwrap()
                .unwrap()
                .existence
                .is_open()
        );
        let commit = store
            .save_workspace_with_terminal_adoptions(
                &state,
                SnapshotBase {
                    workspace: lane.workspace,
                    cards: &lane.cards,
                },
                &[adoption],
            )
            .unwrap();
        lane.workspace = commit.generation;
        lane.cards = commit.card_generations;
        let old = store.load_card(alias, None).unwrap().unwrap();
        assert!(!old.existence.is_open());
        assert!(
            matches!(old.kind,CardKind::Terminal(ref old) if old.id==session.id && old.transcript_path==session.transcript_path)
        );
        let restored = store.load_workspace(state.id, None).unwrap().unwrap();
        assert_eq!(restored.focused, Some(canonical));
        assert_eq!(
            restored.chat_drafts.get(&canonical).map(String::as_str),
            Some("draft")
        );
        let inner = store.lock_inner().unwrap();
        let owner: String = inner
            .connection
            .query_row(
                "SELECT card_id FROM terminal_recipes WHERE terminal_id=?1",
                [session.id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(owner, canonical.to_string());
        let transcript: String = inner
            .connection
            .query_row(
                "SELECT path_json FROM transcript_metadata WHERE terminal_id=?1",
                [session.id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert!(transcript.contains("transcript"));
        drop(inner);
        let replay = store
            .save_workspace_with_terminal_adoptions(
                &state,
                SnapshotBase {
                    workspace: lane.workspace,
                    cards: &lane.cards,
                },
                &[adoption],
            )
            .unwrap();
        lane.workspace = replay.generation;
        lane.cards = replay.card_generations;
        lane.save(&store, &state).unwrap();
    }

    /// Tracks base generations across successive saves the way the writer lane
    /// in `session` does, so tests exercise the same call shape production does.
    #[derive(Debug, Default)]
    struct SaveLane {
        workspace: u64,
        cards: BTreeMap<CardId, u64>,
    }

    fn refused_terminal_owner_fixture(
        store: &StateStore,
        boot_id: &BootId,
    ) -> (WorkspaceState, SaveLane, TerminalPaneAdoption) {
        let mut state = workspace_with_terminal(boot_id);
        let mut lane = SaveLane::default();
        lane.save(store, &state).unwrap();
        state.cards[0].title = "Archived shell".into();
        state.cards[0].existence = Existence::Closed {
            tombstone: Tombstone {
                operation_id: None,
                closed_at_unix_ms: 784,
                reason: Some("user closed".into()),
            },
        };
        state.focused = None;
        lane.save(store, &state).unwrap();
        let mut live = state.cards[0].clone();
        live.id = CardId::new();
        live.generation = 0;
        live.title = "Unsaved live shell".into();
        live.existence = Existence::Open;
        let CardKind::Terminal(terminal) = &live.kind else {
            unreachable!()
        };
        let recovery = TerminalPaneAdoption {
            alias: state.cards[0].id,
            canonical: live.id,
            terminal: terminal.id,
        };
        state
            .chat_drafts
            .insert(live.id, "Unsent work that must survive recovery".into());
        state
            .card_scopes
            .insert(live.id, PathBuf::from("/owned-project"));
        state.focused = Some(live.id);
        state.cards.push(live);
        let refusal = card_refusal(lane.save(store, &state), recovery.canonical);
        assert!(refusal.to_string().contains("already belongs to card"));
        (state, lane, recovery)
    }

    #[test]
    fn ownership_recovery_saves_the_new_pane_and_preserves_its_closed_history() {
        let directory = tempdir().unwrap();
        let boot_id = boot("reviewed-recovery");
        let store =
            StateStore::open(directory.path().join("state.sqlite3"), boot_id.clone()).unwrap();
        let (state, lane, recovery) = refused_terminal_owner_fixture(&store, &boot_id);
        let archived = state.cards[0].clone();
        let commit = store
            .save_workspace_recovering_terminal_owner(
                &state,
                SnapshotBase {
                    workspace: lane.workspace,
                    cards: &lane.cards,
                },
                recovery,
            )
            .unwrap();
        assert!(commit.card_generations.contains_key(&recovery.canonical));
        let restored = store.load_workspace(state.id, None).unwrap().unwrap();
        assert_eq!(restored.chat_drafts, state.chat_drafts);
        assert_eq!(restored.card_scopes, state.card_scopes);
        assert_eq!(restored.focused, Some(recovery.canonical));
        let old = store.load_card(recovery.alias, None).unwrap().unwrap();
        assert_eq!(old.title, archived.title);
        assert_eq!(old.existence, archived.existence);
        assert_eq!(old.kind, archived.kind);
        let inner = store.lock_inner().unwrap();
        let owner: String = inner
            .connection
            .query_row(
                "SELECT card_id FROM terminal_recipes WHERE terminal_id=?1",
                [recovery.terminal.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(owner, recovery.canonical.to_string());
        assert_eq!(
            load_terminal_record(&inner.connection, recovery.canonical).unwrap(),
            match &state.cards[1].kind {
                CardKind::Terminal(session) => session.clone(),
                _ => unreachable!(),
            }
        );
    }

    #[test]
    fn ownership_recovery_rechecks_closed_owner_evidence_and_new_target() {
        for case in [
            "open owner",
            "changed tombstone",
            "stale source",
            "forged continuity",
            "saved target",
        ] {
            let directory = tempdir().unwrap();
            let boot_id = boot(case);
            let store =
                StateStore::open(directory.path().join("state.sqlite3"), boot_id.clone()).unwrap();
            let (mut state, lane, recovery) = refused_terminal_owner_fixture(&store, &boot_id);
            match case {
                "open owner" | "changed tombstone" => {
                    let existence = if case == "open owner" {
                        Existence::Open
                    } else {
                        Existence::Closed {
                            tombstone: Tombstone {
                                operation_id: None,
                                closed_at_unix_ms: 999,
                                reason: None,
                            },
                        }
                    };
                    store
                        .lock_inner()
                        .unwrap()
                        .connection
                        .execute(
                            "UPDATE cards SET existence_json=?1 WHERE card_id=?2",
                            params![to_json(&existence).unwrap(), recovery.alias.to_string()],
                        )
                        .unwrap();
                }
                "stale source" => {
                    store
                        .lock_inner()
                        .unwrap()
                        .connection
                        .execute(
                            "UPDATE cards SET generation=generation+1 WHERE card_id=?1",
                            [recovery.alias.to_string()],
                        )
                        .unwrap();
                }
                "forged continuity" => {
                    for card in &mut state.cards {
                        let CardKind::Terminal(session) = &mut card.kind else {
                            unreachable!()
                        };
                        session.continuity = TerminalContinuity::Live {
                            boot_id: boot_id.clone(),
                            host_session_id: HostSessionId::new("unreviewed"),
                            host_incarnation: HostIncarnation::new("unreviewed"),
                        };
                    }
                }
                "saved target" => {
                    let mut saved = state.clone();
                    saved.cards[1].kind = CardKind::Settings;
                    store
                        .save_workspace(
                            &saved,
                            SnapshotBase {
                                workspace: lane.workspace,
                                cards: &lane.cards,
                            },
                        )
                        .unwrap();
                }
                _ => unreachable!(),
            }
            let before = store.stored_generations(state.id).unwrap();
            assert!(
                store
                    .save_workspace_recovering_terminal_owner(
                        &state,
                        SnapshotBase {
                            workspace: lane.workspace,
                            cards: &lane.cards
                        },
                        recovery
                    )
                    .is_err(),
                "{case}"
            );
            assert_eq!(
                store.stored_generations(state.id).unwrap(),
                before,
                "{case}"
            );
            let owner: String = store
                .lock_inner()
                .unwrap()
                .connection
                .query_row(
                    "SELECT card_id FROM terminal_recipes WHERE terminal_id=?1",
                    [recovery.terminal.to_string()],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(owner, recovery.alias.to_string(), "{case}");
        }
    }

    #[test]
    fn ownership_recovery_rolls_back_the_transfer_when_the_full_snapshot_is_refused() {
        let directory = tempdir().unwrap();
        let boot_id = boot("atomic-recovery");
        let store =
            StateStore::open(directory.path().join("state.sqlite3"), boot_id.clone()).unwrap();
        let (mut state, lane, recovery) = refused_terminal_owner_fixture(&store, &boot_id);
        let mut invalid = state.cards[1].clone();
        invalid.id = CardId::new();
        invalid.kind = CardKind::Settings;
        invalid.width_fraction = 0.0;
        state.cards.push(invalid);
        let before = store.load_card(recovery.alias, None).unwrap().unwrap();
        assert!(
            store
                .save_workspace_recovering_terminal_owner(
                    &state,
                    SnapshotBase {
                        workspace: lane.workspace,
                        cards: &lane.cards
                    },
                    recovery
                )
                .is_err()
        );
        assert!(store.load_card(recovery.canonical, None).unwrap().is_none());
        assert_eq!(
            store.load_card(recovery.alias, None).unwrap().unwrap(),
            before
        );
        assert_eq!(
            store.stored_generations(state.id).unwrap().workspace,
            lane.workspace
        );
        assert_eq!(
            load_terminal_record(&store.lock_inner().unwrap().connection, recovery.alias)
                .unwrap()
                .id,
            recovery.terminal
        );
    }

    impl SaveLane {
        fn save(&mut self, store: &StateStore, state: &WorkspaceState) -> Result<WorkspaceCommit> {
            let commit = store.save_workspace(
                state,
                SnapshotBase {
                    workspace: self.workspace,
                    cards: &self.cards,
                },
            )?;
            self.workspace = commit.generation;
            self.cards.clone_from(&commit.card_generations);
            Ok(commit)
        }
    }

    #[test]
    fn workspace_history_commits_restores_and_defaults_for_legacy_navigation() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("history.sqlite3");
        let boot_id = boot("history-boot");
        let store = StateStore::open(&database, boot_id.clone()).unwrap();
        let mut workspace = workspace_with_terminal(&boot_id);
        workspace.workspace_history = vec![
            WorkspaceDestination::Channel(ChannelId::new()),
            WorkspaceDestination::Worktree(WorktreeId::new()),
            WorkspaceDestination::Folder(ProjectId::new()),
        ];
        SaveLane::default().save(&store, &workspace).unwrap();
        drop(store);
        let store = StateStore::open(&database, boot_id).unwrap();
        assert_eq!(
            store
                .load_workspace(workspace.id, None)
                .unwrap()
                .unwrap()
                .workspace_history,
            workspace.workspace_history
        );
        assert_eq!(
            store
                .load_workspace_manifest(workspace.id)
                .unwrap()
                .unwrap()
                .workspace_history,
            workspace.workspace_history
        );
        drop(store);
        let db = Connection::open(&database).unwrap();
        db.execute(
            "DELETE FROM metadata WHERE key=?1",
            [format!(
                "workspace:{}:navigation:workspace_history",
                workspace.id
            )],
        )
        .unwrap();
        drop(db);
        let store = StateStore::open(&database, boot("history-boot")).unwrap();
        assert!(
            store
                .load_workspace(workspace.id, None)
                .unwrap()
                .unwrap()
                .workspace_history
                .is_empty()
        );
        let mut legacy = serde_json::to_value(&workspace).unwrap();
        legacy.as_object_mut().unwrap().remove("workspace_history");
        assert!(
            serde_json::from_value::<WorkspaceState>(legacy)
                .unwrap()
                .workspace_history
                .is_empty()
        );
    }

    #[test]
    fn unread_agent_updates_survive_autosave_restore_and_read() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("state.db");
        let boot_id = boot("unread");
        let store = StateStore::open(&database, boot_id.clone()).unwrap();
        let mut workspace = workspace_with_terminal(&boot_id);
        let card = workspace.cards[0].id;
        workspace
            .agent_updates
            .insert(card, Some((ProjectId::new(), WorktreeId::new())));
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();
        drop(store);
        let store = StateStore::open(&database, boot_id.clone()).unwrap();
        assert_eq!(
            store
                .load_workspace(workspace.id, None)
                .unwrap()
                .unwrap()
                .agent_updates,
            workspace.agent_updates
        );
        assert_eq!(
            store
                .load_workspace_manifest(workspace.id)
                .unwrap()
                .unwrap()
                .agent_updates,
            workspace.agent_updates
        );
        workspace.agent_updates.clear();
        lane.save(&store, &workspace).unwrap();
        drop(store);
        let store = StateStore::open(&database, boot_id).unwrap();
        assert!(
            store
                .load_workspace(workspace.id, None)
                .unwrap()
                .unwrap()
                .agent_updates
                .is_empty()
        );
    }

    #[test]
    fn unread_agent_updates_cold_restore_drops_unreadable_closed_and_missing_owners() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("partial.db");
        let boot_id = boot("partial-unread");
        let store = StateStore::open(&database, boot_id.clone()).unwrap();
        let mut workspace = workspace_with_terminal(&boot_id);
        let survivor = workspace.cards[0].id;
        let survivor_owner = (ProjectId::new(), WorktreeId::new());
        let mut broken = workspace.cards[0].clone();
        broken.id = CardId::new();
        let broken_id = broken.id;
        let broken_terminal = TerminalId::new();
        let CardKind::Terminal(session) = &mut broken.kind else {
            unreachable!()
        };
        session.id = broken_terminal;
        session.transcript_path = None;
        let mut closed = broken.clone();
        closed.id = CardId::new();
        let closed_id = closed.id;
        closed.existence = Existence::Closed {
            tombstone: Tombstone {
                operation_id: None,
                closed_at_unix_ms: 1,
                reason: None,
            },
        };
        let CardKind::Terminal(session) = &mut closed.kind else {
            unreachable!()
        };
        session.id = TerminalId::new();
        workspace.cards.extend([broken, closed]);
        workspace.agent_updates = BTreeMap::from([
            (survivor, Some(survivor_owner)),
            (broken_id, Some((ProjectId::new(), WorktreeId::new()))),
            (closed_id, Some((ProjectId::new(), WorktreeId::new()))),
            (CardId::new(), Some((ProjectId::new(), WorktreeId::new()))),
        ]);
        SaveLane::default().save(&store, &workspace).unwrap();
        drop(store);
        let db = Connection::open(&database).unwrap();
        db.execute(
            "DELETE FROM terminal_recipes WHERE terminal_id=?1",
            [broken_terminal.to_string()],
        )
        .unwrap();
        drop(db);
        let store = StateStore::open(&database, boot_id).unwrap();
        let restored = store
            .load_workspace_restored(workspace.id, None)
            .unwrap()
            .unwrap();
        assert_eq!(restored.warnings.len(), 1);
        assert_eq!(restored.warnings[0].card, broken_id);
        assert!(!restored.state.cards.iter().any(|card| card.id == broken_id));
        assert_eq!(
            restored.state.agent_updates,
            BTreeMap::from([(survivor, Some(survivor_owner))])
        );
    }

    #[test]
    fn unread_agent_updates_legacy_workspace_metadata_defaults_to_read() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("legacy.db");
        let boot_id = boot("unread-legacy");
        let store = StateStore::open(&database, boot_id.clone()).unwrap();
        let mut workspace = workspace_with_terminal(&boot_id);
        workspace.agent_updates.insert(workspace.cards[0].id, None);
        SaveLane::default().save(&store, &workspace).unwrap();
        drop(store);
        let db = Connection::open(&database).unwrap();
        db.execute(
            "DELETE FROM metadata WHERE key=?1",
            [format!(
                "workspace:{}:navigation:agent_updates",
                workspace.id
            )],
        )
        .unwrap();
        drop(db);
        let store = StateStore::open(&database, boot_id).unwrap();
        assert!(
            store
                .load_workspace(workspace.id, None)
                .unwrap()
                .unwrap()
                .agent_updates
                .is_empty()
        );
        let mut legacy = serde_json::to_value(&workspace).unwrap();
        legacy.as_object_mut().unwrap().remove("agent_updates");
        assert!(
            serde_json::from_value::<WorkspaceState>(legacy)
                .unwrap()
                .agent_updates
                .is_empty()
        );
    }

    #[test]
    fn workspace_managed_image_drafts_roundtrip_additive_metadata_and_legacy_absence() {
        let directory = tempdir().unwrap();
        let boot_id = boot("image-draft-boot");
        let store = StateStore::open(
            directory.path().join("image-drafts.sqlite3"),
            boot_id.clone(),
        )
        .unwrap();
        let mut workspace = workspace_with_terminal(&boot_id);
        let card = workspace.cards[0].id;
        let reference = crate::chat::ImageReference {
            id: uuid::Uuid::new_v4(),
            number: 37,
            device: uuid::Uuid::new_v4(),
            name: "literal {draft} *.png".into(),
            sha256: "a".repeat(64),
            extension: "png".into(),
        };
        let image = crate::chat::Attachment {
            path: "/private/owned/image.png".into(),
            reference: Some(reference.clone()),
        };
        workspace
            .chat_drafts
            .insert(card, format!("Keep {}", reference.token()));
        workspace
            .chat_draft_attachments
            .insert(card, vec![image.clone()]);
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();
        assert_eq!(
            store
                .load_workspace(workspace.id, None)
                .unwrap()
                .unwrap()
                .chat_draft_attachments[&card],
            [image.clone()]
        );
        assert_eq!(
            store
                .load_workspace_manifest(workspace.id)
                .unwrap()
                .unwrap()
                .chat_draft_attachments[&card],
            [image]
        );
        let mut legacy = serde_json::to_value(&workspace).unwrap();
        legacy
            .as_object_mut()
            .unwrap()
            .remove("chat_draft_attachments");
        assert!(
            serde_json::from_value::<WorkspaceState>(legacy)
                .unwrap()
                .chat_draft_attachments
                .is_empty()
        );
        workspace.chat_draft_attachments.clear();
        lane.save(&store, &workspace).unwrap();
        assert!(
            store
                .load_workspace(workspace.id, None)
                .unwrap()
                .unwrap()
                .chat_draft_attachments
                .is_empty()
        );
    }

    #[test]
    fn workspace_chat_drafts_commit_and_restore_with_terminal_cards() {
        let directory = tempdir().unwrap();
        let boot_id = boot("draft-boot");
        let store =
            StateStore::open(directory.path().join("drafts.sqlite3"), boot_id.clone()).unwrap();
        let mut workspace = workspace_with_terminal(&boot_id);
        let card = workspace.cards[0].id;
        workspace
            .chat_drafts
            .insert(card, "unfinished\nmessage".into());
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();
        let restored = store.load_workspace(workspace.id, None).unwrap().unwrap();
        assert_eq!(
            restored.chat_drafts.get(&card).unwrap(),
            "unfinished\nmessage"
        );
        assert_eq!(
            store
                .load_workspace_manifest(workspace.id)
                .unwrap()
                .unwrap()
                .chat_drafts,
            workspace.chat_drafts
        );

        workspace.chat_drafts.clear();
        lane.save(&store, &workspace).unwrap();
        assert!(
            store
                .load_workspace(workspace.id, None)
                .unwrap()
                .unwrap()
                .chat_drafts
                .is_empty()
        );
    }

    /// A closed chat's draft is restored for reopening its conversation,
    /// after a restart too; the window holds a bounded number of them.
    #[test]
    fn kept_chat_drafts_survive_a_restart() {
        use crate::model::{KeptChatDraft, SentAfter};
        let directory = tempdir().unwrap();
        let boot_id = boot("closed-draft-boot");
        let store =
            StateStore::open(directory.path().join("closed.sqlite3"), boot_id.clone()).unwrap();
        let mut workspace = workspace_with_terminal(&boot_id);
        let closed = CardId::new();
        let CardKind::Terminal(terminal) = &workspace.cards[0].kind else {
            unreachable!();
        };
        let returned_terminal = terminal.id;
        let (_, source) = agent_workspace(crate::agent::Provider::Claude);
        let now = now_unix_ms();
        workspace.cards.push(CardState {
            id: closed,
            kind: CardKind::Chat(source.clone()),
            existence: Existence::Closed {
                tombstone: crate::model::Tombstone {
                    closed_at_unix_ms: now,
                    operation_id: None,
                    reason: None,
                },
            },
            ..workspace.cards[0].clone()
        });
        let draft = |text: &str, at: i64| KeptChatDraft {
            text: text.into(),
            attachments: Vec::new(),
            waiting: vec![crate::chat::QueuedMessage {
                id: "queued-1".into(),
                text: "queued".into(),
                editable: true,
                delivery: Default::default(),
                attachments: Vec::new(),
            }],
            confirmed_waiting: None,
            restored_queue: None,
            sending: true,
            sent_after: SentAfter::Same("user-1".into()),
            closed_at_unix_ms: at,
            returned_terminal: None,
        };
        let returned = KeptChatDraft {
            returned_terminal: Some(returned_terminal),
            ..draft("unsent", now)
        };
        workspace.kept_chat_drafts.insert(closed, returned.clone());
        for index in 0..KeptChatDraft::LIMIT {
            workspace
                .kept_chat_drafts
                .insert(CardId::new(), draft("older", now - 1 - index as i64));
        }
        let expired = CardId::new();
        workspace.kept_chat_drafts.insert(
            expired,
            draft("expired", now - KeptChatDraft::RETENTION_MS - 60_000),
        );
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();
        let restored = store.load_workspace(workspace.id, None).unwrap().unwrap();
        assert_eq!(restored.kept_chat_drafts.len(), KeptChatDraft::LIMIT);
        assert_eq!(restored.kept_chat_drafts[&closed], returned);
        let saved = store.saved_conversations().unwrap();
        assert_eq!(saved[0].card, closed);
        assert_eq!(saved[0].session, source);
        assert!(!saved[0].open);
        assert!(
            !restored.kept_chat_drafts.contains_key(&expired),
            "a draft past its retention is not kept"
        );
        assert!(
            !restored
                .kept_chat_drafts
                .values()
                .any(|kept| kept.closed_at_unix_ms == now - KeptChatDraft::LIMIT as i64),
            "the oldest gives way"
        );

        workspace.kept_chat_drafts.clear();
        lane.save(&store, &workspace).unwrap();
        assert!(
            store
                .load_workspace(workspace.id, None)
                .unwrap()
                .unwrap()
                .kept_chat_drafts
                .is_empty()
        );
    }

    /// A chat closed before the daemon answered for it, or that the daemon
    /// refused to stop, is still known after a restart, so its outcome is
    /// reported then rather than lost with the window.
    #[test]
    fn chats_still_stopping_survive_a_restart() {
        use crate::model::StoppingChat;
        let directory = tempdir().unwrap();
        let store =
            StateStore::open(directory.path().join("stopping.sqlite3"), boot("chat-boot")).unwrap();
        let (mut workspace, chat) = agent_workspace(crate::agent::Provider::Claude);
        let pending = StoppingChat {
            session: chat.clone(),
            card: CardId::new(),
            title: "Plan the release".into(),
            close_receipt: Some(uuid::Uuid::new_v4()),
            refused: None,
            dismissed: false,
            stopped: false,
        };
        let refused = StoppingChat {
            refused: Some("the provider did not exit".into()),
            dismissed: true,
            card: CardId::new(),
            ..pending.clone()
        };
        let stopped = StoppingChat {
            stopped: true,
            card: CardId::new(),
            ..pending.clone()
        };
        workspace.stopping_chats = vec![pending, refused, stopped];
        workspace
            .pending_chat_pane_removals
            .insert(workspace.cards[0].id, chat);
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();
        let restored = store.load_workspace(workspace.id, None).unwrap().unwrap();
        assert_eq!(restored.stopping_chats, workspace.stopping_chats);
        assert_eq!(
            restored.pending_chat_pane_removals,
            workspace.pending_chat_pane_removals
        );

        workspace.stopping_chats.clear();
        workspace.pending_chat_pane_removals.clear();
        lane.save(&store, &workspace).unwrap();
        let restored = store.load_workspace(workspace.id, None).unwrap().unwrap();
        assert!(restored.stopping_chats.is_empty());
        assert!(restored.pending_chat_pane_removals.is_empty());
    }

    #[test]
    fn a_named_window_snapshot_keeps_a_chat_close_receipt_needed() {
        use crate::model::StoppingChat;
        let directory = tempdir().unwrap();
        let primary = directory.path().join("primary.sqlite3");
        let copy = directory.path().join("named.sqlite3");
        let store = StateStore::open(&primary, boot("chat-boot")).unwrap();
        let (mut workspace, chat) = agent_workspace(crate::agent::Provider::Claude);
        let receipt = uuid::Uuid::new_v4();
        workspace.stopping_chats.push(StoppingChat {
            session: chat,
            card: CardId::new(),
            title: String::new(),
            close_receipt: Some(receipt),
            refused: None,
            dismissed: false,
            stopped: false,
        });
        let mut lane = SaveLane::default();
        let before_copy = lane.save(&store, &workspace).unwrap();
        StateStore::copy_snapshot(&primary, &copy).unwrap();

        workspace.stopping_chats.clear();
        workspace
            .pending_chat_close_acknowledgements
            .insert(receipt);
        lane.save(&store, &workspace).unwrap();
        let restored = store.load_workspace(workspace.id, None).unwrap().unwrap();
        assert!(restored.stopping_chats.is_empty());
        assert_eq!(
            restored.pending_chat_close_acknowledgements,
            [receipt].into()
        );

        let other = uuid::Uuid::new_v4();
        let mut candidates = [receipt, other].into();
        exclude_claimed_chat_close_receipts(&primary, &mut candidates).unwrap();
        assert_eq!(candidates, [receipt, other].into());
        exclude_claimed_chat_close_receipts(&copy, &mut candidates).unwrap();
        assert_eq!(candidates, [other].into());

        let copy_store = StateStore::open(&copy, boot("chat-boot")).unwrap();
        let mut copy_lane = SaveLane {
            workspace: before_copy.generation,
            cards: before_copy.card_generations,
        };
        copy_lane.save(&copy_store, &workspace).unwrap();
        let mut candidates = [receipt].into();
        exclude_claimed_chat_close_receipts(&copy, &mut candidates).unwrap();
        assert_eq!(candidates, [receipt].into());
    }

    #[test]
    fn a_pending_pane_close_is_saved_with_its_tombstone_until_settled() {
        use crate::workspace_model::views::{Change, Pane, PendingPaneClose, Scope};

        let directory = tempdir().unwrap();
        let store =
            StateStore::open(directory.path().join("close.sqlite3"), boot("chat-boot")).unwrap();
        let (mut workspace, _) = agent_workspace(crate::agent::Provider::Claude);
        let before = Pane::from_card(&workspace.cards[0], None).unwrap();
        let repository = directory.path().to_owned();
        let registry = uuid::Uuid::new_v4();
        let operation = OperationId::new();
        workspace.cards[0].existence = Existence::Closed {
            tombstone: Tombstone {
                operation_id: Some(operation),
                closed_at_unix_ms: 1,
                reason: None,
            },
        };
        workspace.focused = None;
        let card = before.id;
        workspace.pending_pane_closes.insert(
            card,
            PendingPaneClose {
                registry,
                scope: Scope::Worktree {
                    repository: repository.clone(),
                    path: repository.clone(),
                },
                revision: 12,
                operation,
                change: Change::RemoveSource {
                    registry,
                    repository,
                    before,
                    terminal: None,
                    capture: None,
                },
                placement: None,
            },
        );
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();
        let load = || store.load_workspace(workspace.id, None).unwrap().unwrap();
        let restored = load();
        assert_eq!(restored.pending_pane_closes, workspace.pending_pane_closes);
        assert_eq!(restored.cards[0].existence, workspace.cards[0].existence);

        workspace.pending_pane_closes.clear();
        lane.save(&store, &workspace).unwrap();
        let restored = load();
        assert!(restored.pending_pane_closes.is_empty());
        assert_eq!(restored.cards[0].existence, workspace.cards[0].existence);
    }

    fn agent_workspace(provider: crate::agent::Provider) -> (WorkspaceState, crate::chat::Session) {
        let mut workspace = workspace_with_terminal(&boot("chat-boot"));
        let CardKind::Terminal(source) = &mut workspace.cards[0].kind else {
            unreachable!()
        };
        let id = "77777777-1111-4111-8111-111111111111";
        source.launch.program = provider.executable().into();
        source.launch.arguments = vec![
            if provider == crate::agent::Provider::Codex {
                "resume"
            } else {
                "--resume"
            }
            .into(),
            id.into(),
        ];
        source.resume_hint = crate::model::agent_recovery::hint_from_launch(&source.launch);
        let chat = crate::chat::Session {
            native_continuity: Default::default(),
            owned_codex_listener: None,
            id: source.id,
            launch: crate::chat::Launch {
                provider,
                recipe: source.launch.clone(),
                session_id: Some(id.into()),
                draft_model: None,
            },
            proof: None,
            terminal: Some(Box::new(source.clone())),
        };
        (workspace, chat)
    }

    fn retained_image_fixture(number: u64) -> crate::chat::Attachment {
        crate::chat::Attachment {
            path: format!("/private/owned/image-{number}.png").into(),
            reference: Some(crate::chat::ImageReference {
                id: uuid::Uuid::from_u128(u128::from(number) + 1000),
                number,
                device: uuid::Uuid::from_u128(77),
                name: format!("Image {number}"),
                sha256: "a".repeat(64),
                extension: "png".into(),
            }),
        }
    }

    #[cfg(feature = "host")]
    #[test]
    fn migration_labels_distinguish_untitled_console_terminals_by_recorded_start() {
        let root = crate::test_fixture::tempdir().unwrap();
        let selected_root = fs::canonicalize(std::env::temp_dir()).unwrap();
        assert_eq!(
            fs::canonicalize(root.path()).unwrap().parent(),
            Some(selected_root.as_path())
        );
        let path = root.path().join("window.sqlite");
        let store = StateStore::open(&path, boot("chat-boot")).unwrap();
        let config = root.path().join("claude-fixture");
        let transcripts = config.join("projects/-alpha");
        std::fs::create_dir_all(&transcripts).unwrap();
        let (mut workspace, _) = agent_workspace(crate::agent::Provider::Claude);
        let template = workspace.cards[0].clone();
        workspace.cards.clear();
        for (id, timestamp) in [
            (
                "77777777-1111-4111-8111-111111111111",
                "2026-11-09T14:02:00Z",
            ),
            (
                "77777777-2222-4222-8222-222222222222",
                "2026-11-09T14:17:00Z",
            ),
        ] {
            let mut card = template.clone();
            card.id = CardId::new();
            card.title = "Claude Code".into();
            let CardKind::Terminal(terminal) = &mut card.kind else {
                unreachable!()
            };
            terminal.id = TerminalId::new();
            terminal.launch.working_directory = "/alpha".into();
            terminal.launch.arguments = vec!["--resume".into(), id.into()];
            terminal
                .launch
                .environment
                .insert("HOME".into(), root.path().display().to_string());
            terminal
                .launch
                .environment
                .insert("CLAUDE_CONFIG_DIR".into(), config.display().to_string());
            terminal.resume_hint = crate::model::agent_recovery::hint_from_launch(&terminal.launch);
            // Accepted consoles launch the companion; their exact provider
            // identity remains in the saved resume hint.
            terminal.launch.program = "/fixture/bin/cagents".into();
            terminal.launch.arguments = vec![
                "agent".into(),
                "console".into(),
                crate::model::AgentId::new().to_string(),
            ];
            std::fs::write(
                transcripts.join(format!("{id}.jsonl")),
                format!("{{\"timestamp\":\"{timestamp}\"}}\n"),
            )
            .unwrap();
            workspace.cards.push(card);
        }
        workspace.focused = Some(workspace.cards[0].id);
        SaveLane::default().save(&store, &workspace).unwrap();
        let mut budget = MigrationInspectionBudget::new(Instant::now() + Duration::from_secs(30));
        let panes = read_labeled_migration_sessions_with_budget(&path, &mut budget).unwrap();
        assert_eq!(panes.len(), 2);
        assert_ne!(panes[0].label, panes[1].label);
        for pane in panes {
            assert!(
                pane.label
                    .starts_with("Untitled conversation in alpha, started "),
                "{}",
                pane.label
            );
            assert!(!pane.label.contains("unavailable"));
        }
    }

    /// What a provider held is kept with the open chat that showed it, and
    /// a store written before the key existed reads as holding nothing (#2208).
    #[test]
    fn waiting_messages_are_saved_for_open_chats_and_absent_keys_read_empty() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("waiting.sqlite3");
        let store = StateStore::open(&path, boot("chat-boot")).unwrap();
        let (mut workspace, source) = agent_workspace(crate::agent::Provider::Claude);
        let chat = workspace.cards[0].id;
        workspace.cards[0].kind = CardKind::Chat(source);
        let mut message =
            crate::chat::QueuedMessage::new("queued-1".into(), "Then run the tests".into());
        message.attachments = vec![crate::chat::Attachment::file("/project/notes.txt")];
        let queue = crate::model::SavedQueue {
            host: Some(HostSessionProof {
                host_session_id: "daemon".into(),
                boot_id: "chat-boot".into(),
                host_incarnation: "1".into(),
            }),
            messages: vec![message],
            stopped: false,
            restored: None,
        };
        workspace.chat_waiting_messages.insert(chat, queue.clone());
        // A card this workspace no longer holds keeps nothing.
        workspace
            .chat_waiting_messages
            .insert(CardId::new(), queue.clone());
        SaveLane::default().save(&store, &workspace).unwrap();
        drop(store);
        let reopened = StateStore::open(&path, boot("chat-boot")).unwrap();
        let saved = reopened
            .load_workspace(workspace.id, None)
            .unwrap()
            .unwrap();
        assert_eq!(saved.chat_waiting_messages, HashMap::from([(chat, queue)]));
        reopened
            .lock_inner()
            .unwrap()
            .connection
            .execute(
                "DELETE FROM metadata WHERE key LIKE '%:navigation:chat_waiting_messages'",
                [],
            )
            .unwrap();
        drop(reopened);
        let older = StateStore::open(&path, boot("chat-boot")).unwrap();
        assert!(
            older
                .load_workspace(workspace.id, None)
                .unwrap()
                .unwrap()
                .chat_waiting_messages
                .is_empty()
        );
    }

    #[test]
    fn an_exit_queue_receipt_is_saved_with_only_its_source_draft() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("restored-queue.sqlite3");
        let store = StateStore::open(&path, boot("chat-boot")).unwrap();
        let (mut workspace, mut source) = agent_workspace(crate::agent::Provider::Claude);
        let chat = workspace.cards[0].id;
        workspace.cards[0].kind = CardKind::Chat(source.clone());
        workspace.chat_drafts.insert(chat, "returned prompt".into());
        let queue = crate::model::SavedQueue {
            restored: Some(crate::model::RestoredQueue {
                source: source.id,
                ids: vec!["prompt-1".into()],
            }),
            ..Default::default()
        };
        workspace.chat_waiting_messages.insert(chat, queue.clone());
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();
        let saved = store.load_workspace(workspace.id, None).unwrap().unwrap();
        assert_eq!(saved.chat_drafts[&chat], "returned prompt");
        assert_eq!(saved.chat_waiting_messages[&chat], queue);

        source.id = TerminalId::new();
        workspace.cards[0].kind = CardKind::Chat(source);
        lane.save(&store, &workspace).unwrap();
        let saved = store.load_workspace(workspace.id, None).unwrap().unwrap();
        assert_eq!(saved.chat_drafts[&chat], "returned prompt");
        assert!(!saved.chat_waiting_messages.contains_key(&chat));
    }

    #[test]
    fn chat_draft_models_are_saved_for_unstarted_chats_and_absent_keys_read_empty() {
        for started in [false, true] {
            let directory = tempdir().unwrap();
            let path = directory.path().join("draft-models.sqlite3");
            let store = StateStore::open(&path, boot("chat-boot")).unwrap();
            let (mut workspace, mut source) = agent_workspace(crate::agent::Provider::Claude);
            if !started {
                source.launch.session_id = None;
            }
            source.terminal = None;
            let chat = workspace.cards[0].id;
            let model = crate::model::ChatDraftModel {
                session: source.id,
                provider: crate::agent::Provider::Claude,
                model: Some("other-model".into()),
                reasoning: Some("low".into()),
            };
            workspace.cards[0].kind = CardKind::Chat(source);
            workspace.chat_draft_models.insert(chat, model.clone());
            workspace
                .chat_draft_models
                .insert(CardId::new(), model.clone());
            SaveLane::default().save(&store, &workspace).unwrap();
            drop(store);
            let reopened = StateStore::open(&path, boot("chat-boot")).unwrap();
            let saved = reopened
                .load_workspace(workspace.id, None)
                .unwrap()
                .unwrap();
            let expected = if started {
                HashMap::new()
            } else {
                HashMap::from([(chat, model)])
            };
            assert_eq!(saved.chat_draft_models, expected);
            reopened
                .lock_inner()
                .unwrap()
                .connection
                .execute(
                    "DELETE FROM metadata WHERE key LIKE '%:navigation:chat_draft_models'",
                    [],
                )
                .unwrap();
            drop(reopened);
            let older = StateStore::open(&path, boot("chat-boot")).unwrap();
            assert!(
                older
                    .load_workspace(workspace.id, None)
                    .unwrap()
                    .unwrap()
                    .chat_draft_models
                    .is_empty()
            );
        }
    }

    #[test]
    fn an_adopted_replacement_does_not_reopen_on_the_drafts_choice() {
        let directory = crate::test_fixture::tempdir().unwrap();
        let path = directory.path().join("adopted-model.sqlite3");
        let store = StateStore::open(&path, boot("chat-boot")).unwrap();
        let (mut workspace, mut source) = agent_workspace(crate::agent::Provider::Claude);
        source.launch.session_id = None;
        source.terminal = None;
        let card = workspace.cards[0].id;
        workspace.cards[0].kind = CardKind::Chat(source.clone());
        workspace.chat_draft_models.insert(
            card,
            crate::model::ChatDraftModel {
                session: source.id,
                provider: crate::agent::Provider::Claude,
                model: Some("haiku".into()),
                reasoning: Some("low".into()),
            },
        );
        SaveLane::default().save(&store, &workspace).unwrap();
        // A peer's unstarted draft of the same provider is adopted, and the
        // process ends before the snapshot that would drop the choice.
        let mut replacement = source.clone();
        replacement.id = TerminalId::new();
        assert!(replacement.is_unstarted());
        store
            .adopt_chat_identity(card, source.id, &replacement)
            .unwrap();
        drop(store);
        let reopened = StateStore::open(&path, boot("chat-boot")).unwrap();
        let saved = reopened
            .load_workspace(workspace.id, None)
            .unwrap()
            .unwrap();
        assert_eq!(
            saved
                .cards
                .iter()
                .find(|state| state.id == card)
                .unwrap()
                .kind,
            CardKind::Chat(replacement)
        );
        assert!(saved.chat_draft_models.is_empty());
    }

    #[test]
    fn workspace_state_without_draft_models_deserializes() {
        let mut value = serde_json::to_value(WorkspaceState::default()).unwrap();
        value.as_object_mut().unwrap().remove("chat_draft_models");
        let restored = serde_json::from_value::<WorkspaceState>(value).unwrap();
        assert!(restored.chat_draft_models.is_empty());
    }

    #[test]
    fn retained_chat_copy_is_atomic_idempotent_and_never_rewrites_canonical() {
        for stage in ["source", "upgraded", "replaced"] {
            let directory = tempdir().unwrap();
            let path = directory.path().join("copy.sqlite3");
            let store = StateStore::open(&path, boot("chat-boot")).unwrap();
            let (mut workspace, mut source) = agent_workspace(crate::agent::Provider::Claude);
            source.terminal = None;
            source.proof = Some(HostSessionProof {
                host_session_id: "old".into(),
                boot_id: boot("chat-boot"),
                host_incarnation: "old".into(),
            });
            let original = workspace.cards[0].id;
            workspace.cards[0].kind = CardKind::Chat(source.clone());
            workspace
                .chat_drafts
                .insert(original, "Canonical draft untouched".into());
            workspace.agent_updates.insert(original, None);
            workspace
                .chat_draft_attachments
                .insert(original, vec![retained_image_fixture(13)]);
            let mut lane = SaveLane::default();
            lane.save(&store, &workspace).unwrap();
            let mut canonical = source.clone();
            if stage != "source" {
                canonical.proof.as_mut().unwrap().host_incarnation = "new".into();
                store
                    .rebind_chat_upgrade(original, &source, &canonical)
                    .unwrap();
            }
            if stage == "replaced" {
                let expected = canonical.id;
                canonical.id = TerminalId::new();
                // An explicit replacement first installs an unstarted
                // conversation; its first confirmed snapshot names the thread.
                let proof = canonical.proof.take();
                canonical.launch.session_id = None;
                canonical.launch.recipe.arguments = vec!["--verbose".into()];
                store
                    .replace_chat_identity(original, expected, &canonical)
                    .unwrap();
                canonical.launch.session_id = Some("replacement-thread".into());
                canonical.proof = proof;
                let mut started = workspace.clone();
                started.cards[0].kind = CardKind::Chat(canonical.clone());
                lane.save(&store, &started).unwrap();
            }
            let before = store.load_card(original, None).unwrap().unwrap();
            let mut card = workspace.cards[0].clone();
            card.id = CardId::new();
            let copy = RetainedChatCopy {
                workspace: workspace.id,
                source_card: original,
                source: source.clone(),
                copy: card,
                draft: "Exact saved text  \nsecond line 🦀".into(),
                // A chosen file is kept beside the managed image (#2202).
                attachments: vec![
                    retained_image_fixture(29),
                    crate::chat::Attachment::file("/project/notes.txt"),
                ],
                draft_model: None,
                scope: None,
                channel: None,
            };
            let committed = store.preserve_chat_copy(&copy).unwrap();
            let retry = store.preserve_chat_copy(&copy).unwrap();
            assert_eq!(
                (retry.generation, retry.card_generations),
                (committed.generation, committed.card_generations),
                "{stage}"
            );
            assert_eq!(
                store.load_card(original, None).unwrap().unwrap(),
                before,
                "{stage}"
            );
            for mutation in [
                "text",
                "images",
                "image-path",
                "image-label",
                "image-duplicate",
                "file-path",
                "source",
                "descriptor",
                "origin",
                "occupied",
            ] {
                let mut changed = copy.clone();
                match mutation {
                    "text" => changed.draft.push('!'),
                    "images" => changed.attachments.clear(),
                    "image-path" => changed.attachments[0].path = "/other/image.png".into(),
                    "image-label" => changed.attachments[0].reference.as_mut().unwrap().number += 1,
                    "image-duplicate" => changed.attachments.push(changed.attachments[0].clone()),
                    "file-path" => changed.attachments[1].path = "/project/other.txt".into(),
                    "source" => {
                        changed
                            .source
                            .launch
                            .recipe
                            .arguments
                            .push("--changed".into());
                        changed.copy.kind = CardKind::Chat(changed.source.clone());
                    }
                    "descriptor" => changed.source.id = TerminalId::new(),
                    "origin" => changed.source_card = CardId::new(),
                    "occupied" => changed.copy.id = original,
                    _ => unreachable!(),
                }
                assert!(
                    store.preserve_chat_copy(&changed).is_err(),
                    "{stage}: {mutation}"
                );
                assert_eq!(
                    store.stored_generations(workspace.id).unwrap().workspace,
                    committed.generation
                );
            }
            let mut projected = workspace.clone();
            copy.project(&mut projected).unwrap();
            assert_eq!(
                projected.chat_draft_attachments[&copy.copy.id],
                copy.attachments
            );
            assert_eq!(
                projected.chat_draft_attachments[&original],
                workspace.chat_draft_attachments[&original]
            );
            projected
                .chat_draft_attachments
                .insert(copy.copy.id, vec![retained_image_fixture(42)]);
            assert!(
                copy.project(&mut projected).is_err(),
                "projection cannot reinterpret accepted image metadata"
            );
            drop(store);
            let reopened = StateStore::open(&path, boot("chat-boot")).unwrap();
            let saved = reopened
                .load_workspace(workspace.id, None)
                .unwrap()
                .unwrap();
            assert_eq!(
                saved
                    .cards
                    .iter()
                    .find(|card| card.id == copy.copy.id)
                    .unwrap()
                    .kind,
                CardKind::Chat(source.clone())
            );
            assert_eq!(saved.chat_drafts[&copy.copy.id], copy.draft);
            assert_eq!(
                saved.chat_draft_attachments[&copy.copy.id],
                copy.attachments
            );
            assert_eq!(
                saved.chat_draft_attachments[&original],
                workspace.chat_draft_attachments[&original]
            );
            assert_eq!(saved.chat_drafts[&original], "Canonical draft untouched");
            assert_eq!(saved.agent_updates, workspace.agent_updates);
            assert!(saved.local_only_cards.contains(&copy.copy.id));
            assert_eq!(saved.pending_chat_admissions[&copy.copy.id], source);
            assert_eq!(
                saved.card_scopes[&copy.copy.id],
                source.launch.recipe.working_directory
            );
            let inner = reopened.lock_inner().unwrap();
            let receipt = metadata(
                &inner.connection,
                &format!(
                    "workspace:{}:retained_chat_copy:{}",
                    workspace.id, copy.copy.id
                ),
            )
            .unwrap()
            .unwrap();
            assert_eq!(receipt.len(), 64);
            assert!(!receipt.contains("Exact saved text"));
        }
    }

    #[test]
    fn retained_chat_copy_checkpoint_keeps_model_without_workspace_snapshot() {
        let directory = crate::test_fixture::tempdir().unwrap();
        let path = directory.path().join("model-copy.sqlite3");
        let store = StateStore::open(&path, boot("chat-boot")).unwrap();
        let (mut workspace, mut source) = agent_workspace(crate::agent::Provider::Claude);
        source.launch.session_id = None;
        source.terminal = None;
        let original = workspace.cards[0].id;
        workspace.cards[0].kind = CardKind::Chat(source.clone());
        let model = crate::model::ChatDraftModel {
            session: source.id,
            provider: crate::agent::Provider::Claude,
            model: Some("haiku".into()),
            reasoning: Some("low".into()),
        };
        workspace.chat_draft_models.insert(original, model.clone());
        SaveLane::default().save(&store, &workspace).unwrap();
        let mut replacement = source.clone();
        replacement.id = TerminalId::new();
        store
            .replace_chat_identity(original, source.id, &replacement)
            .unwrap();
        let mut card = workspace.cards[0].clone();
        card.id = CardId::new();
        let copy = RetainedChatCopy {
            workspace: workspace.id,
            source_card: original,
            source,
            copy: card,
            draft: "Keep this draft's text and choice".into(),
            attachments: Vec::new(),
            draft_model: None,
            scope: None,
            channel: None,
        };
        // A serialized request exercises the standalone checkpoint payload.
        let mut request = serde_json::to_value(copy).unwrap();
        request["draft_model"] = serde_json::to_value(&model).unwrap();
        let copy: RetainedChatCopy = serde_json::from_value(request).unwrap();
        let committed = store.preserve_chat_copy(&copy).unwrap();
        drop(store);
        // No full workspace snapshot follows the independent checkpoint.
        let reopened = StateStore::open(&path, boot("chat-boot")).unwrap();
        let replayed = reopened.preserve_chat_copy(&copy).unwrap();
        assert_eq!(replayed.generation, committed.generation);
        let saved = reopened
            .load_workspace(workspace.id, None)
            .unwrap()
            .unwrap();
        assert_eq!(saved.chat_drafts[&copy.copy.id], copy.draft);
        assert_eq!(saved.chat_draft_models.get(&copy.copy.id), Some(&model));
        // The replacement now on the original card is another draft.
        assert_eq!(saved.chat_draft_models.get(&original), None);
        assert_eq!(
            reopened.load_card(original, None).unwrap().unwrap().kind,
            CardKind::Chat(replacement)
        );
    }

    #[test]
    fn retained_image_copy_rolls_back_all_fields_when_image_metadata_cannot_commit() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("copy-failure.sqlite3");
        let store = StateStore::open(&path, boot("chat-boot")).unwrap();
        let (mut workspace, source) = agent_workspace(crate::agent::Provider::Claude);
        let original = workspace.cards[0].id;
        workspace.cards[0].kind = CardKind::Chat(source.clone());
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();
        let before = store.load_workspace(workspace.id, None).unwrap().unwrap();
        let mut card = workspace.cards[0].clone();
        card.id = CardId::new();
        let copy = RetainedChatCopy {
            workspace: workspace.id,
            source_card: original,
            source,
            copy: card,
            draft: String::new(),
            attachments: vec![retained_image_fixture(29)],
            draft_model: None,
            scope: None,
            channel: None,
        };
        store
            .lock_inner()
            .unwrap()
            .connection
            .execute_batch(
                "CREATE TRIGGER refuse_retained_images BEFORE INSERT ON metadata
             WHEN NEW.key LIKE '%:navigation:chat_draft_attachments'
             BEGIN SELECT RAISE(ABORT, 'fixture refuses image metadata'); END;",
            )
            .unwrap();
        assert!(store.preserve_chat_copy(&copy).is_err());
        assert!(store.load_card(copy.copy.id, None).unwrap().is_none());
        assert_eq!(
            store.load_workspace(workspace.id, None).unwrap().unwrap(),
            before
        );
        store
            .lock_inner()
            .unwrap()
            .connection
            .execute_batch("DROP TRIGGER refuse_retained_images")
            .unwrap();
        store.preserve_chat_copy(&copy).unwrap();
        drop(store);
        let reopened = StateStore::open(&path, boot("chat-boot")).unwrap();
        let saved = reopened
            .load_workspace(workspace.id, None)
            .unwrap()
            .unwrap();
        assert!(saved.chat_drafts[&copy.copy.id].is_empty());
        assert_eq!(
            saved.chat_draft_attachments[&copy.copy.id],
            copy.attachments
        );
    }

    #[test]
    fn empty_retained_image_metadata_preserves_legacy_receipt_bytes_and_replay_defaults() {
        #[derive(Serialize)]
        struct LegacyCopy<'a> {
            workspace: WorkspaceId,
            source_card: CardId,
            source: &'a crate::chat::Session,
            copy: &'a CardState,
            draft: &'a str,
            scope: &'a Option<PathBuf>,
            channel: Option<crate::model::ChannelId>,
        }
        let (workspace, source) = agent_workspace(crate::agent::Provider::Claude);
        let mut card = workspace.cards[0].clone();
        card.id = CardId::new();
        card.kind = CardKind::Chat(source.clone());
        let copy = RetainedChatCopy {
            workspace: workspace.id,
            source_card: workspace.cards[0].id,
            source,
            copy: card,
            draft: "Legacy exact bytes \n🦀".into(),
            attachments: Vec::new(),
            draft_model: None,
            scope: None,
            channel: None,
        };
        let legacy = LegacyCopy {
            workspace: copy.workspace,
            source_card: copy.source_card,
            source: &copy.source,
            copy: &copy.copy,
            draft: &copy.draft,
            scope: &copy.scope,
            channel: copy.channel,
        };
        let old_bytes = to_json(&legacy).unwrap();
        assert_eq!(
            to_json(&copy).unwrap(),
            old_bytes,
            "old receipt SHA256 input is byte-identical"
        );
        let old_request = serde_json::from_str::<RetainedChatCopy>(&old_bytes).unwrap();
        assert_eq!(old_request, copy);
        assert!(old_request.draft_model.is_none());
        let directory = tempdir().unwrap();
        let path = directory.path().join("legacy-copy.sqlite3");
        let store = StateStore::open(&path, boot("chat-boot")).unwrap();
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();
        let committed = store.preserve_chat_copy(&old_request).unwrap();
        drop(store);
        let reopened = StateStore::open(&path, boot("chat-boot")).unwrap();
        let replayed = reopened.preserve_chat_copy(&copy).unwrap();
        assert_eq!(
            (replayed.generation, replayed.card_generations),
            (committed.generation, committed.card_generations),
            "legacy receipt remains replayable after reopening"
        );
    }

    #[test]
    fn migration_inspection_names_saved_panes_without_splitting_details() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("labels.sqlite3");
        let store = StateStore::open(&path, boot("chat-boot")).unwrap();
        let project = ProjectState {
            id: ProjectId::new(),
            generation: 0,
            name: "alpha".into(),
            repository: "/alpha".into(),
            kind: Default::default(),
            existence: Existence::Open,
        };
        store.save_project(&project).unwrap();
        let (mut workspace, source) = agent_workspace(crate::agent::Provider::Claude);
        let card = workspace.cards[0].id;
        workspace.cards[0].title = "Pane Details: keep verbatim".into();
        workspace.cards[0].kind = CardKind::Chat(source.clone());
        workspace.channels.push(ProjectChannel {
            id: ChannelId::new(),
            project_id: project.id,
            title: "Release Details: rollout".into(),
            title_source: Default::default(),
            ordinal: 1,
            shared: false,
            cards: vec![card],
            focused: Some(card),
            checkout: None,
        });
        SaveLane::default().save(&store, &workspace).unwrap();
        let original = std::fs::read(&path).unwrap();
        let mut budget = MigrationInspectionBudget::new(Instant::now() + Duration::from_secs(30));
        budget.remaining_rows = 1;
        let panes = read_labeled_migration_sessions_with_budget(&path, &mut budget).unwrap();
        assert_eq!(panes.len(), 1);
        assert_eq!(
            panes[0].label,
            "Pane Details: keep verbatim · Release Details: rollout · alpha"
        );
        assert!(!panes[0].inert);
        assert_eq!(
            budget.remaining_rows, 0,
            "labels consume bytes, not another pane row"
        );
        assert_eq!(std::fs::read(&path).unwrap(), original);
    }

    #[test]
    fn migration_inspection_names_unchanneled_panes_by_their_saved_sidebar_project() {
        for mode in ["subdirectory", "explicit-scope", "component-prefix"] {
            let directory = tempdir().unwrap();
            let path = directory.path().join("scoped-labels.sqlite3");
            let store = StateStore::open(&path, boot("chat-boot")).unwrap();
            let project = ProjectState {
                id: ProjectId::new(),
                generation: 0,
                name: "Custom cagents name".into(),
                repository: "/projects/cagents".into(),
                kind: Default::default(),
                existence: Existence::Open,
            };
            store.save_project(&project).unwrap();
            store
                .save_project(&ProjectState {
                    id: ProjectId::new(),
                    generation: 0,
                    name: "Parent workspace".into(),
                    repository: "/projects".into(),
                    kind: Default::default(),
                    existence: Existence::Open,
                })
                .unwrap();
            let root = PathBuf::from("/projects/cagents/.worktrees/update-outcomes");
            store
                .save_worktree(&WorktreeState {
                    id: WorktreeId::new(),
                    project_id: project.id,
                    generation: 0,
                    path: root.clone(),
                    branch: Some("feat/update-outcomes".into()),
                    existence: Existence::Open,
                })
                .unwrap();
            let (mut workspace, mut source) = agent_workspace(crate::agent::Provider::Claude);
            source.terminal = None;
            source.launch.recipe.working_directory = match mode {
                "explicit-scope" => "/tmp/unrelated-launch".into(),
                "component-prefix" => "/projects/cagents-other/src".into(),
                _ => root.join("src"),
            };
            let card = workspace.cards[0].id;
            workspace.cards[0].title = "Inspect Details: scope".into();
            workspace.cards[0].kind = CardKind::Chat(source);
            if mode == "explicit-scope" {
                workspace.card_scopes.insert(card, root);
            }
            SaveLane::default().save(&store, &workspace).unwrap();
            let before = std::fs::read(&path).unwrap();
            let mut budget =
                MigrationInspectionBudget::new(Instant::now() + Duration::from_secs(30));
            budget.remaining_rows = 1;
            let panes = read_labeled_migration_sessions_with_budget(&path, &mut budget).unwrap();
            assert_eq!(panes.len(), 1);
            assert_eq!(
                panes[0].label,
                if mode == "component-prefix" {
                    "Inspect Details: scope · Parent workspace"
                } else {
                    "Inspect Details: scope · Custom cagents name"
                },
                "{mode}"
            );
            assert_eq!(budget.remaining_rows, 0);
            assert_eq!(std::fs::read(&path).unwrap(), before);
        }
    }

    #[test]
    fn migration_inspection_omits_only_exact_retained_local_chat_sources() {
        for mode in [
            "retained",
            "shared",
            "unmarked",
            "wrong-source",
            "wrong-card",
            "legacy",
        ] {
            let directory = tempdir().unwrap();
            let path = directory.path().join("source.sqlite3");
            let store = StateStore::open(&path, boot("chat-boot")).unwrap();
            let (mut workspace, source) = agent_workspace(crate::agent::Provider::Codex);
            let card = workspace.cards[0].id;
            workspace.cards[0].kind = CardKind::Chat(source.clone());
            workspace.chat_drafts.insert(card, "Saved text only".into());
            if mode != "shared" {
                workspace.local_only_cards.insert(card);
            }
            if mode != "unmarked" {
                workspace
                    .pending_chat_admissions
                    .insert(card, source.clone());
            }
            SaveLane::default().save(&store, &workspace).unwrap();
            // Valid writers prune mismatched markers. Model damaged/stale
            // metadata internally to prove the read-only intake also refuses
            // to infer inertness from a different source or card identity.
            if matches!(mode, "wrong-source" | "wrong-card" | "legacy") {
                let mut inner = store.lock_inner().unwrap();
                let transaction = inner.connection.transaction().unwrap();
                let key = format!(
                    "workspace:{}:navigation:pending_chat_admissions",
                    workspace.id
                );
                if mode == "legacy" {
                    transaction
                        .execute("DELETE FROM metadata WHERE key = ?1", [&key])
                        .unwrap();
                    transaction
                        .execute(
                            "DELETE FROM metadata WHERE key = ?1",
                            [format!(
                                "workspace:{}:navigation:local_only_cards",
                                workspace.id
                            )],
                        )
                        .unwrap();
                } else {
                    let mut marked = source.clone();
                    let marked_card = if mode == "wrong-card" {
                        CardId::new()
                    } else {
                        marked.launch.recipe.arguments.push("--different".into());
                        card
                    };
                    set_metadata(
                        &transaction,
                        &key,
                        &to_json(&HashMap::from([(marked_card, marked)])).unwrap(),
                    )
                    .unwrap();
                }
                transaction.commit().unwrap();
            }
            drop(store);
            let before = std::fs::read(&path).unwrap();
            let sessions = read_open_migration_sessions(&path).unwrap();
            if mode == "retained" {
                assert!(sessions.is_empty());
            } else {
                assert_eq!(sessions, vec![(card, CardKind::Chat(source))], "{mode}");
            }
            assert_eq!(std::fs::read(&path).unwrap(), before, "{mode}");
        }
    }

    #[test]
    fn migration_inspection_retained_metadata_is_bounded_and_fail_closed() {
        for value in ["not JSON".to_owned(), " ".repeat(4 * 1024 * 1024 + 1)] {
            let directory = tempdir().unwrap();
            let path = directory.path().join("source.sqlite3");
            let store = StateStore::open(&path, boot("chat-boot")).unwrap();
            let (mut workspace, source) = agent_workspace(crate::agent::Provider::Codex);
            let card = workspace.cards[0].id;
            workspace.cards[0].kind = CardKind::Chat(source.clone());
            workspace.local_only_cards.insert(card);
            workspace.pending_chat_admissions.insert(card, source);
            SaveLane::default().save(&store, &workspace).unwrap();
            let mut inner = store.lock_inner().unwrap();
            let transaction = inner.connection.transaction().unwrap();
            set_metadata(
                &transaction,
                &format!(
                    "workspace:{}:navigation:pending_chat_admissions",
                    workspace.id
                ),
                &value,
            )
            .unwrap();
            transaction.commit().unwrap();
            drop(inner);
            drop(store);
            let before = std::fs::read(&path).unwrap();
            assert!(read_open_migration_sessions(&path).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), before);
        }
    }

    #[test]
    fn migration_session_inventory_budget_spans_windows_and_precedes_json_decode() {
        let directory = tempdir().unwrap();
        let mut paths = Vec::new();
        for index in 0..2 {
            let path = directory.path().join(format!("source-{index}.sqlite3"));
            let store = StateStore::open(&path, boot("chat-boot")).unwrap();
            let (mut workspace, source) = agent_workspace(crate::agent::Provider::Codex);
            workspace.cards[0].kind = CardKind::Chat(source);
            SaveLane::default().save(&store, &workspace).unwrap();
            drop(store);
            paths.push(path);
        }
        let before = paths
            .iter()
            .map(std::fs::read)
            .collect::<std::io::Result<Vec<_>>>()
            .unwrap();
        let connection =
            Connection::open_with_flags(&paths[0], OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let inspection_bytes: u64 = connection
            .query_row(
                "SELECT length(CAST(content_json AS BLOB)) + length(CAST(title AS BLOB)) +
                 (SELECT coalesce(sum(length(CAST(value AS BLOB))), 0) FROM metadata
                  WHERE key LIKE '%:navigation:local_only_cards'
                     OR key LIKE '%:navigation:pending_chat_admissions'
                     OR key LIKE '%:navigation:threads'
                     OR key LIKE '%:navigation:card_scopes')
                 FROM cards WHERE kind_tag='chat'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        drop(connection);
        for row_limited in [false, true] {
            let mut budget =
                MigrationInspectionBudget::new(Instant::now() + Duration::from_secs(30));
            if row_limited {
                budget.remaining_rows = 1;
            } else {
                budget.remaining_bytes = inspection_bytes;
            }
            assert_eq!(
                read_open_migration_sessions_with_budget(&paths[0], &mut budget)
                    .unwrap()
                    .len(),
                1
            );
            assert!(
                read_open_migration_sessions_with_budget(&paths[1], &mut budget)
                    .unwrap_err()
                    .to_string()
                    .contains("inventory exceeds")
            );
        }
        for (path, original) in paths.iter().zip(before) {
            assert_eq!(std::fs::read(path).unwrap(), original);
        }

        let connection = Connection::open(&paths[1]).unwrap();
        connection
            .execute(
                "UPDATE cards SET content_json='not valid JSON' WHERE kind_tag='chat'",
                [],
            )
            .unwrap();
        drop(connection);
        let mut budget = MigrationInspectionBudget::new(Instant::now() + Duration::from_secs(30));
        budget.remaining_bytes = 0;
        assert!(
            read_open_migration_sessions_with_budget(&paths[1], &mut budget)
                .unwrap_err()
                .to_string()
                .contains("inventory exceeds"),
            "budget must refuse before decoding the oversized inventory"
        );
        let missing = directory.path().join("must-not-open.sqlite3");
        let mut expired = MigrationInspectionBudget::new(Instant::now());
        assert!(
            read_open_migration_sessions_with_budget(&missing, &mut expired)
                .unwrap_err()
                .to_string()
                .contains("bounded budget")
        );
        assert!(!missing.exists());
    }

    #[test]
    fn migration_session_inspection_refuses_future_window_schema_without_writing() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("future-source.sqlite3");
        let store = StateStore::open(&path, boot("chat-boot")).unwrap();
        let workspace = workspace_with_terminal(&boot("chat-boot"));
        SaveLane::default().save(&store, &workspace).unwrap();
        drop(store);
        let connection = Connection::open(&path).unwrap();
        connection
            .pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION + 1)
            .unwrap();
        drop(connection);
        let before = std::fs::read(&path).unwrap();
        let error = read_open_migration_sessions(&path).unwrap_err();
        assert!(
            matches!(error, StoreError::UnsupportedSchema { found, supported }
            if found == CURRENT_SCHEMA_VERSION + 1 && supported == CURRENT_SCHEMA_VERSION)
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn migration_inspection_reads_schema4_without_migrating_and_open_migrates_it() {
        let directory = tempdir().unwrap();
        let fixture = directory.path().join("current.sqlite3");
        let path = directory.path().join("september-window.sqlite3");
        let store = StateStore::open(&fixture, boot("recorded-boot")).unwrap();
        let mut workspace = workspace_with_terminal(&boot("recorded-boot"));
        let card = workspace.cards[0].id;
        workspace
            .chat_drafts
            .insert(card, "unsent retained draft".into());
        SaveLane::default().save(&store, &workspace).unwrap();
        drop(store);
        let mut connection = Connection::open(&path).unwrap();
        let transaction = connection.transaction().unwrap();
        migrate_to_v1(&transaction).unwrap();
        migrate_to_v2(&transaction).unwrap();
        migrate_to_v3(&transaction).unwrap();
        migrate_to_v4(&transaction).unwrap();
        transaction.pragma_update(None, "user_version", 4).unwrap();
        transaction.commit().unwrap();
        connection
            .execute("ATTACH DATABASE ?1 AS fixture", [fixture.to_str().unwrap()])
            .unwrap();
        connection.execute_batch(
            "INSERT INTO workspaces SELECT * FROM fixture.workspaces;
             INSERT INTO cards SELECT * FROM fixture.cards;
             INSERT INTO terminal_recipes SELECT terminal_id,card_id,generation,recipe_json,continuity_json,resume_hint,updated_at_unix_ms FROM fixture.terminal_recipes;
             INSERT INTO transcript_metadata SELECT * FROM fixture.transcript_metadata;
             INSERT INTO metadata SELECT * FROM fixture.metadata;
             DETACH DATABASE fixture;"
        ).unwrap();
        drop(connection);
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(
            read_open_migration_sessions(&path).unwrap(),
            vec![(card, workspace.cards[0].kind.clone())]
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            bytes,
            "preview must leave the historical store byte-for-byte intact"
        );
        let reopened = StateStore::open(&path, boot("recorded-boot")).unwrap();
        assert_eq!(reopened.schema_version().unwrap(), CURRENT_SCHEMA_VERSION);
        let loaded = reopened
            .load_workspace(workspace.id, None)
            .unwrap()
            .unwrap();
        assert_eq!(
            loaded.chat_drafts.get(&card),
            Some(&"unsent retained draft".to_owned())
        );
        assert_eq!(loaded.cards[0].id, card);
    }

    #[test]
    fn migration_session_sql_bounds_all_normalized_fields_before_decoding() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("bounded-source.sqlite3");
        let store = StateStore::open(&path, boot("chat-boot")).unwrap();
        let workspace = workspace_with_terminal(&boot("chat-boot"));
        let card = workspace.cards[0].id;
        SaveLane::default().save(&store, &workspace).unwrap();
        drop(store);
        let connection = Connection::open(&path).unwrap();
        assert!(
            connection
                .query_row(
                    "SELECT content_json IS NULL FROM cards WHERE card_id=?1",
                    [card.to_string()],
                    |row| row.get::<_, bool>(0)
                )
                .unwrap()
        );
        assert_eq!(
            read_migration_session_at(&connection, card, "terminal", None).unwrap(),
            workspace.cards[0].kind
        );
        // Non-ASCII forces a byte limit rather than a character-count limit.
        let oversized = "🦀".repeat(1024 * 1024 + 1);
        // Deliberately corrupt a referenced terminal identity only inside this
        // rollback-only fixture transaction. Otherwise SQLite correctly refuses
        // the UPDATE before the read-only allocation guard can inspect it.
        connection
            .execute_batch("BEGIN; PRAGMA defer_foreign_keys=ON;")
            .unwrap();
        for column in [
            "terminal_id",
            "recipe_json",
            "continuity_json",
            "resume_hint",
            "recovery_origin",
            "owned_codex_listener",
            "predecessor",
        ] {
            let original: Option<String> = connection
                .query_row(
                    &format!("SELECT {column} FROM terminal_recipes WHERE card_id=?1"),
                    [card.to_string()],
                    |row| row.get(0),
                )
                .unwrap();
            connection
                .execute(
                    &format!("UPDATE terminal_recipes SET {column}=?2 WHERE card_id=?1"),
                    params![card.to_string(), &oversized],
                )
                .unwrap();
            let error = read_migration_session_at(&connection, card, "terminal", None)
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("oversized immutable descriptor"),
                "field {column}: {error}"
            );
            connection
                .execute(
                    &format!("UPDATE terminal_recipes SET {column}=?2 WHERE card_id=?1"),
                    params![card.to_string(), original],
                )
                .unwrap();
        }
        let original:String=connection.query_row("SELECT path_json FROM transcript_metadata WHERE terminal_id=(SELECT terminal_id FROM terminal_recipes WHERE card_id=?1)",[card.to_string()],|row|row.get(0)).unwrap();
        connection.execute("UPDATE transcript_metadata SET path_json=?2 WHERE terminal_id=(SELECT terminal_id FROM terminal_recipes WHERE card_id=?1)",params![card.to_string(),&oversized]).unwrap();
        assert!(
            read_migration_session_at(&connection, card, "terminal", None)
                .unwrap_err()
                .to_string()
                .contains("oversized immutable descriptor")
        );
        connection.execute("UPDATE transcript_metadata SET path_json=?2 WHERE terminal_id=(SELECT terminal_id FROM terminal_recipes WHERE card_id=?1)",params![card.to_string(),original]).unwrap();
        assert_eq!(
            read_migration_session_at(&connection, card, "terminal", None).unwrap(),
            workspace.cards[0].kind
        );
        connection.execute_batch("ROLLBACK;").unwrap();
    }

    #[test]
    fn migration_session_inspection_is_read_only_and_reconstructs_exact_terminal_and_chat_rows() {
        for chat in [false, true] {
            let directory = tempdir().unwrap();
            let path = directory.path().join("migration-source.sqlite3");
            let store = StateStore::open(&path, boot("chat-boot")).unwrap();
            let (mut workspace, source) = agent_workspace(crate::agent::Provider::Codex);
            if chat {
                workspace.cards[0].kind = CardKind::Chat(source);
            }
            let expected = (workspace.cards[0].id, workspace.cards[0].kind.clone());
            let mut lane = SaveLane::default();
            lane.save(&store, &workspace).unwrap();
            drop(store);
            let before = std::fs::read(&path).unwrap();
            assert_eq!(read_open_migration_sessions(&path).unwrap(), vec![expected]);
            assert_eq!(
                std::fs::read(&path).unwrap(),
                before,
                "inspection cannot migrate or update the database"
            );
            let store = StateStore::open(&path, boot("chat-boot")).unwrap();
            workspace.cards[0].existence = Existence::Closed {
                tombstone: Tombstone {
                    operation_id: None,
                    closed_at_unix_ms: 1,
                    reason: Some("fixture closed".into()),
                },
            };
            workspace.focused = None;
            lane.save(&store, &workspace).unwrap();
            assert!(read_open_migration_sessions(&path).unwrap().is_empty());
        }
    }

    #[test]
    fn editor_navigation_is_window_local_and_legacy_metadata_defaults_empty() {
        use crate::model::{RepositoryNavigation, RepositoryView};
        use std::os::unix::ffi::OsStringExt;
        let directory = tempdir().unwrap();
        let boot_id = boot("editor-navigation");
        let store =
            StateStore::open(directory.path().join("editors.sqlite3"), boot_id.clone()).unwrap();
        let mut first = workspace_with_terminal(&boot_id);
        let card = first.cards[0].id;
        let view = RepositoryView {
            project: ProjectId::new(),
            repository: "/repo/.git".into(),
            worktree: "/repo".into(),
            selected_file: None,
        };
        first.cards[0].kind = CardKind::Repository(view.clone());
        first.workspace_history = vec![WorkspaceDestination::Folder(view.project)];
        let raw_path = PathBuf::from(std::ffi::OsString::from_vec(b"file-\xff.txt".to_vec()));
        first.repository_navigation.insert(
            card,
            RepositoryNavigation {
                project: view.project,
                worktree: view.worktree.clone(),
                selected_file: Some(raw_path.clone()),
                editor: None,
            },
        );
        let mut second = first.clone();
        second.id = WorkspaceId::new();
        second.workspace_history.clear();
        second
            .repository_navigation
            .get_mut(&card)
            .unwrap()
            .selected_file = Some("different.txt".into());
        let mut lane = SaveLane::default();
        lane.save(&store, &first).unwrap();
        // Each window owns its storage while projecting the same shared pane.
        let second_store = StateStore::open(
            directory.path().join("second-window.sqlite3"),
            boot_id.clone(),
        )
        .unwrap();
        let mut second_lane = SaveLane::default();
        second_lane.save(&second_store, &second).unwrap();
        assert_eq!(
            store
                .load_workspace(first.id, None)
                .unwrap()
                .unwrap()
                .workspace_history,
            first.workspace_history
        );
        assert!(
            second_store
                .load_workspace(second.id, None)
                .unwrap()
                .unwrap()
                .workspace_history
                .is_empty()
        );
        assert_eq!(
            store
                .load_workspace(first.id, None)
                .unwrap()
                .unwrap()
                .repository_navigation[&card]
                .selected_file,
            Some(raw_path)
        );
        assert_eq!(
            second_store
                .load_workspace(second.id, None)
                .unwrap()
                .unwrap()
                .repository_navigation[&card]
                .selected_file,
            Some("different.txt".into())
        );
        let mut legacy = serde_json::to_value(&first).unwrap();
        legacy
            .as_object_mut()
            .unwrap()
            .remove("repository_navigation");
        let restored: WorkspaceState = serde_json::from_value(legacy).unwrap();
        assert!(restored.repository_navigation.is_empty());
        let empty = workspace_with_terminal(&boot_id);
        let mut lane = SaveLane::default();
        lane.save(&store, &empty).unwrap();
        store
            .lock_inner()
            .unwrap()
            .connection
            .execute(
                "DELETE FROM metadata WHERE key = ?1",
                [format!(
                    "workspace:{}:navigation:repository_navigation",
                    empty.id
                )],
            )
            .unwrap();
        assert!(
            store
                .load_workspace_manifest(empty.id)
                .unwrap()
                .unwrap()
                .repository_navigation
                .is_empty()
        );
    }

    #[test]
    fn session_navigation_reads_open_terminals_and_closed_conversations_without_writing() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("navigation.sqlite3");
        let (mut workspace, session) = agent_workspace(crate::agent::Provider::Claude);
        let store = StateStore::open(&path, boot("navigation")).unwrap();
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();
        let CardKind::Terminal(terminal) = &workspace.cards[0].kind else {
            panic!("terminal fixture");
        };
        assert_eq!(
            read_navigable_session_ids(&path).unwrap(),
            vec![terminal.id]
        );
        workspace.cards[0].kind = CardKind::Chat(session.clone());
        workspace.cards[0].existence = Existence::Closed {
            tombstone: crate::model::Tombstone {
                operation_id: None,
                closed_at_unix_ms: 1,
                reason: None,
            },
        };
        workspace.focused = None;
        lane.save(&store, &workspace).unwrap();
        let before = store.stored_generations(workspace.id).unwrap().workspace;
        assert_eq!(read_navigable_session_ids(&path).unwrap(), vec![session.id]);
        assert_eq!(
            store.stored_generations(workspace.id).unwrap().workspace,
            before
        );
    }

    #[test]
    fn returned_chat_queue_checkpoint_requires_saved_composer_and_exact_history() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("queue-checkpoint.sqlite3");
        let (mut workspace, session) = agent_workspace(crate::agent::Provider::Claude);
        let origin = workspace.cards[0].id;
        workspace.cards[0].kind = CardKind::Chat(session.clone());
        workspace.cards[0].existence = Existence::Closed {
            tombstone: crate::model::Tombstone {
                operation_id: None,
                closed_at_unix_ms: 1,
                reason: None,
            },
        };
        workspace.focused = None;
        let mut recipient_card = workspace.cards[0].clone();
        let recipient = CardId::new();
        recipient_card.id = recipient;
        recipient_card.existence = Existence::Open;
        recipient_card.kind = CardKind::Chat(crate::chat::Session {
            id: TerminalId::new(),
            terminal: None,
            ..session.clone()
        });
        workspace.cards.push(recipient_card);
        let fingerprint = crate::chat::exited_queue_fingerprint(["one"]);
        let key = (session.id, fingerprint);
        let wrong_source = (TerminalId::new(), fingerprint);
        let next_key = (session.id, crate::chat::exited_queue_fingerprint(["two"]));
        workspace.returned_chat_queues.insert(
            origin,
            BTreeMap::from([(key, Some(recipient)), (wrong_source, Some(recipient))]),
        );

        let store = StateStore::open(&path, boot("queue-checkpoint")).unwrap();
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();
        let workspace_id = workspace.id;
        let read = || store.load_workspace(workspace_id, None).unwrap().unwrap();
        assert!(read().returned_chat_queues.is_empty());
        assert!(!store.has_returned_chat_queue(origin, key).unwrap());
        workspace
            .chat_drafts
            .insert(recipient, "recovered queue".into());
        let receipts = std::mem::take(&mut workspace.returned_chat_queues);
        let composer = lane.save(&store, &workspace).unwrap();
        assert!(read().returned_chat_queues.is_empty());

        workspace.returned_chat_queues = receipts;
        let checkpoint = lane.save(&store, &workspace).unwrap();
        assert_eq!(checkpoint.generation, composer.generation + 1);
        assert_eq!(checkpoint.card_generations, composer.card_generations);
        let replay = lane.save(&store, &workspace).unwrap();
        assert_eq!(replay.generation, checkpoint.generation);
        assert_eq!(
            read().returned_chat_queues,
            BTreeMap::from([(origin, BTreeMap::from([(key, None)]))])
        );
        assert!(store.has_returned_chat_queue(origin, key).unwrap());
        assert!(!store.has_returned_chat_queue(origin, wrong_source).unwrap());
        assert!(!store.has_returned_chat_queue(origin, next_key).unwrap());
        let file = crate::chat::Attachment::file("/project/notes.txt");
        workspace.kept_chat_drafts.insert(
            origin,
            crate::model::KeptChatDraft {
                text: "independently typed".into(),
                attachments: vec![file.clone()],
                waiting: vec![crate::chat::QueuedMessage::new(
                    "one".into(),
                    "already returned".into(),
                )],
                confirmed_waiting: Some(Box::new(crate::model::ConfirmedQueueSource {
                    source: session.clone(),
                    account_scope: None,
                    confirmed_session: session.launch.session_id.clone(),
                    fingerprint: Some(fingerprint),
                    direct_queue_ids: None,
                })),
                closed_at_unix_ms: now_unix_ms(),
                ..Default::default()
            },
        );
        workspace.returned_chat_queues.clear();
        lane.save(&store, &workspace).unwrap();
        let restored = read();
        let draft = &restored.kept_chat_drafts[&origin];
        assert_eq!(draft.text, "independently typed");
        assert_eq!(draft.attachments, [file]);
        assert!(draft.waiting.is_empty());
        assert!(draft.confirmed_waiting.is_none());
        assert!(read().returned_chat_queues[&origin].contains_key(&key));

        let inner = store.lock_inner().unwrap();
        inner
            .connection
            .execute("DELETE FROM cards WHERE card_id = ?1", [origin.to_string()])
            .unwrap();
        drop(inner);
        assert!(read().returned_chat_queues.is_empty());
        assert!(!store.has_returned_chat_queue(origin, key).unwrap());
    }

    #[test]
    fn saved_conversations_retain_closed_chats_after_restart_and_omit_drafts() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("resume.sqlite3");
        let (mut workspace, session) = agent_workspace(crate::agent::Provider::Claude);
        let card = workspace.cards[0].id;
        workspace.cards[0].kind = CardKind::Chat(session.clone());
        let store = StateStore::open(&path, boot("resume-boot")).unwrap();
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();
        workspace.cards[0].existence = Existence::Closed {
            tombstone: crate::model::Tombstone {
                operation_id: None,
                closed_at_unix_ms: 1,
                reason: Some("closed by user".into()),
            },
        };
        workspace.focused = None;
        lane.save(&store, &workspace).unwrap();
        drop(store);
        let store = StateStore::open(&path, boot("next-boot")).unwrap();
        let saved = store.saved_conversations().unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].card, card);
        assert!(!saved[0].open);
        assert_eq!(saved[0].session, session);
        let mut draft = session;
        draft.launch.session_id = None;
        workspace.cards = vec![CardState {
            id: CardId::new(),
            existence: Existence::Open,
            kind: CardKind::Chat(draft),
            ..workspace.cards[0].clone()
        }]
        .into();
        let base = store.stored_generations(workspace.id).unwrap();
        store
            .save_workspace(
                &workspace,
                SnapshotBase {
                    workspace: base.workspace,
                    cards: &base.cards,
                },
            )
            .unwrap();
        assert_eq!(store.saved_conversations().unwrap().len(), 1);
        store
            .lock_inner()
            .unwrap()
            .connection
            .execute(
                "UPDATE cards SET content_json = '{invalid' WHERE card_id = ?1",
                [workspace.cards[0].id.to_string()],
            )
            .unwrap();
        assert_eq!(store.saved_conversations().unwrap().len(), 1);
        assert_eq!(
            read_navigable_session_ids(&path).unwrap(),
            vec![saved[0].session.id]
        );
    }

    #[test]
    fn saved_session_ownership_reads_channels_and_scopes_without_changing_the_window() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("other-window.sqlite3");
        let store = StateStore::open(&path, boot("owner")).unwrap();
        let project = ProjectState {
            id: ProjectId::new(),
            generation: 0,
            name: "Child".into(),
            repository: directory.path().join("parent/child"),
            kind: crate::model::ProjectKind::Folder,
            existence: Existence::Open,
        };
        store.save_project(&project).unwrap();
        let mut workspace = workspace_with_terminal(&boot("owner"));
        let card = workspace.cards[0].id;
        let CardKind::Terminal(terminal) = &workspace.cards[0].kind else {
            unreachable!()
        };
        let terminal_id = terminal.id;
        workspace.channels.push(ProjectChannel {
            title_source: Default::default(),
            id: ChannelId::new(),
            project_id: project.id,
            title: "Owned outside cwd".into(),
            ordinal: 0,
            shared: true,
            cards: vec![card],
            focused: Some(card),
            checkout: None,
        });
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();
        let before = store
            .load_workspace_manifest(workspace.id)
            .unwrap()
            .unwrap();
        assert_eq!(
            read_project_session_owners(&path).unwrap(),
            vec![(
                terminal_id,
                SavedSessionOwner::Project(project.repository.clone())
            )]
        );
        assert_eq!(
            store
                .load_workspace_manifest(workspace.id)
                .unwrap()
                .unwrap()
                .generation,
            before.generation
        );
        let channel = workspace.channels[0].id;
        workspace.channels[0].shared = false;
        lane.save(&store, &workspace).unwrap();
        assert_eq!(
            read_project_session_owners(&path).unwrap(),
            vec![(
                terminal_id,
                SavedSessionOwner::UnpublishedChannel {
                    id: channel,
                    repository: project.repository.clone(),
                }
            )]
        );
        for registered in [false, true] {
            let mut ownership = crate::project_sessions::ProjectSessionOwnership::default();
            crate::project_sessions::add_saved_owners(
                &mut ownership,
                &project.repository,
                Ok(vec![path.clone()]),
                |id| Ok(registered && id == channel),
            )
            .unwrap();
            let scope = crate::project_sessions::ProjectSessionScope::new(
                vec![project.repository.clone()],
                Vec::new(),
            );
            assert_eq!(
                ownership.contains(terminal_id, &project.repository, &scope),
                registered
            );
        }
        workspace.channels[0].shared = true;
        let mut channels = workspace.channels.clone();
        workspace.channels.clear();
        workspace
            .card_scopes
            .insert(card, directory.path().join("parent/child"));
        lane.save(&store, &workspace).unwrap();
        assert_eq!(
            read_project_session_owners(&path).unwrap(),
            vec![(
                terminal_id,
                SavedSessionOwner::Directory(directory.path().join("parent/child"))
            )]
        );
        let other = ProjectState {
            id: ProjectId::new(),
            repository: directory.path().join("parent"),
            ..project.clone()
        };
        store.save_project(&other).unwrap();
        channels.push(ProjectChannel {
            title_source: Default::default(),
            id: ChannelId::new(),
            project_id: other.id,
            ..channels[0].clone()
        });
        let connection = Connection::open(&path).unwrap();
        connection
            .execute(
                "UPDATE metadata SET value = ?1 WHERE key = ?2",
                params![
                    to_json(&channels).unwrap(),
                    format!("workspace:{}:navigation:{CHANNELS_FIELD}", workspace.id)
                ],
            )
            .unwrap();
        // Ownership must not need to restore a recipe or normalize away a
        // contradictory claim in an older or damaged saved window.
        connection
            .execute("UPDATE terminal_recipes SET recipe_json = 'invalid'", [])
            .unwrap();
        assert_eq!(
            read_project_session_owners(&path).unwrap(),
            vec![
                (terminal_id, SavedSessionOwner::Project(project.repository)),
                (terminal_id, SavedSessionOwner::Project(other.repository)),
            ]
        );
    }

    #[test]
    fn project_channels_round_trip_and_invalid_ownership_is_atomic() {
        let directory = tempdir().unwrap();
        let store =
            StateStore::open(directory.path().join("channels.sqlite3"), boot("boot-a")).unwrap();
        let mut workspace = workspace_with_terminal(&boot("boot-a"));
        let card = workspace.cards[0].id;
        let unrelated = workspace_with_terminal(&boot("boot-a")).cards.remove(0);
        let unrelated_id = unrelated.id;
        workspace.cards.push(unrelated);
        let project_id = ProjectId::new();
        let id = ChannelId::new();
        workspace.channels.push(ProjectChannel {
            title_source: Default::default(),
            id,
            project_id,
            title: "Investigate startup".into(),
            ordinal: 0,
            // Both halves of the join rule have to survive a restart. If they
            // did not, a reopened window would treat every channel as unshared
            // and republish the ones that were deleted while it was closed.
            shared: true,
            cards: vec![card],
            focused: Some(card),
            checkout: None,
        });
        workspace.active_channel = Some(id);
        workspace.active_worktree = Some("/tmp".into());
        let identity = uuid::Uuid::new_v4();
        workspace.workspace_model_identity = Some(identity);
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();
        let manifest = store
            .load_workspace_manifest(workspace.id)
            .unwrap()
            .unwrap();
        assert_eq!(manifest.channels, workspace.channels);
        assert_eq!(manifest.active_channel, Some(id));
        let restored = store.load_workspace(workspace.id, None).unwrap().unwrap();
        assert_eq!(restored.channels, workspace.channels);
        assert_eq!(restored.active_channel, Some(id));
        assert_eq!(restored.focused, Some(card));
        assert_eq!(restored.workspace_model_identity, Some(identity));
        assert_eq!(
            restored
                .cards
                .iter()
                .map(|card| card.id)
                .collect::<Vec<_>>(),
            vec![card, unrelated_id]
        );
        workspace.channels.push(ProjectChannel {
            title_source: Default::default(),
            id: ChannelId::new(),
            project_id,
            title: "Conflicting owner".into(),
            ordinal: 0,
            shared: false,
            cards: vec![card],
            focused: Some(card),
            checkout: None,
        });
        workspace.active_channel = None;
        let refuses = |lane: &mut SaveLane, workspace: &WorkspaceState, check| {
            let error = lane.save(&store, workspace).unwrap_err();
            assert!(
                matches!(&error, StoreError::InvalidState(violation) if violation.check() == check),
                "{error}"
            );
        };
        refuses(
            &mut lane,
            &workspace,
            "channel {} references missing or multiply owned card {id}",
        );
        workspace.channels[1].cards = vec![unrelated_id];
        refuses(&mut lane, &workspace, "channel {} has invalid focus");

        workspace.channels[1].focused = Some(unrelated_id);
        workspace.cards[1].existence = Existence::Closing {
            operation_id: OperationId::new(),
        };
        refuses(&mut lane, &workspace, "channel {} has invalid focus");

        workspace.focused = Some(unrelated_id);
        refuses(
            &mut lane,
            &workspace,
            "workspace {} focuses missing or closed card {}",
        );
        let after = store
            .load_workspace_manifest(workspace.id)
            .unwrap()
            .unwrap();
        assert_eq!(after.channels, manifest.channels);
        assert_eq!(after.active_channel, Some(id));
        assert_eq!(after.generation, manifest.generation);
    }

    #[test]
    fn chat_conversion_round_trip_preserves_transcript_and_rejects_stale_card_cas() {
        let directory = tempdir().unwrap();
        let store =
            StateStore::open(directory.path().join("chat.sqlite3"), boot("chat-boot")).unwrap();
        let (mut workspace, chat) = agent_workspace(crate::agent::Provider::Omp);
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();
        let terminal_generation = lane.cards.clone();
        let metadata = TranscriptMetadata {
            path: chat
                .terminal
                .as_ref()
                .unwrap()
                .transcript_path
                .clone()
                .unwrap(),
            byte_len: 128,
            durable_offset: 96,
            updated_at_unix_ms: 1,
            location: None,
        };
        store
            .save_transcript_metadata(chat.id, &metadata, 0)
            .unwrap();
        workspace.cards[0].kind = CardKind::Chat(chat.clone());
        lane.save(&store, &workspace).unwrap();
        let restored = store.load_workspace(workspace.id, None).unwrap().unwrap();
        assert_eq!(restored.cards[0].kind, CardKind::Chat(chat.clone()));
        let mut terminal = chat.terminal.as_deref().cloned().unwrap();
        terminal.id = TerminalId::new();
        terminal.continuity = TerminalContinuity::RelaunchAvailable {
            recipe: terminal.launch.clone(),
            last_exit: None,
        };
        workspace.cards[0].kind = CardKind::Terminal(terminal.clone());
        assert!(matches!(
            store.save_workspace(
                &workspace,
                SnapshotBase {
                    workspace: lane.workspace,
                    cards: &terminal_generation,
                }
            ),
            Err(StoreError::StaleGeneration { .. })
        ));
        assert_eq!(
            store
                .load_card(workspace.cards[0].id, None)
                .unwrap()
                .unwrap()
                .kind,
            CardKind::Chat(chat.clone())
        );
        lane.save(&store, &workspace).unwrap();
        assert_eq!(
            store
                .load_card(workspace.cards[0].id, None)
                .unwrap()
                .unwrap()
                .kind,
            CardKind::Terminal(terminal.clone())
        );
        let (_, restored_metadata) = store
            .load_transcript_metadata(terminal.id)
            .unwrap()
            .unwrap();
        assert_eq!(restored_metadata.path, metadata.path);
        assert_eq!(restored_metadata.byte_len, 128);
        assert_eq!(restored_metadata.durable_offset, 96);
        assert!(store.load_transcript_metadata(chat.id).unwrap().is_none());
    }

    fn descriptor_admission_fixture(
        path: &Path,
    ) -> (
        StateStore,
        CardId,
        crate::chat::Session,
        crate::chat::Session,
    ) {
        let store = StateStore::open(path, boot("chat-boot")).unwrap();
        let (mut workspace, source) = agent_workspace(crate::agent::Provider::Claude);
        let card = workspace.cards[0].id;
        workspace.cards[0].kind = CardKind::Chat(source.clone());
        SaveLane::default().save(&store, &workspace).unwrap();
        let mut replacement = source.clone();
        replacement
            .launch
            .recipe
            .environment
            .insert("DESCRIPTOR_TEST".into(), "replacement".into());
        (store, card, source, replacement)
    }

    #[test]
    fn descriptor_writer_admission_preserves_exact_cas_and_idempotent_current_profile() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("state.sqlite3");
        let (store, card, source, replacement) = descriptor_admission_fixture(&path);
        let mut stale = source.clone();
        stale
            .launch
            .recipe
            .environment
            .insert("DESCRIPTOR_TEST".into(), "stale".into());
        assert!(
            store
                .rebind_chat_descriptor(card, &stale, &replacement)
                .is_err()
        );
        assert_eq!(
            store.load_card(card, None).unwrap().unwrap().kind,
            CardKind::Chat(source.clone())
        );
        store
            .rebind_chat_descriptor(card, &source, &replacement)
            .unwrap();
        let changes = store.lock_inner().unwrap().connection.total_changes();
        store
            .rebind_chat_descriptor(card, &source, &replacement)
            .unwrap();
        assert_eq!(
            store.lock_inner().unwrap().connection.total_changes(),
            changes,
            "idempotence still writes nothing"
        );
        assert_eq!(
            store.load_card(card, None).unwrap().unwrap().kind,
            CardKind::Chat(replacement)
        );
    }

    #[test]
    fn descriptor_writer_refuses_old_schema_and_changed_connection_without_repair() {
        for refusal in ["old-schema", "foreign-keys", "synchronous", "journal"] {
            let directory = tempdir().unwrap();
            let path = directory.path().join("state.sqlite3");
            let (store, card, source, replacement) = descriptor_admission_fixture(&path);
            let changes = {
                let inner = store.lock_inner().unwrap();
                match refusal {
                    "old-schema" => inner
                        .connection
                        .pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION - 1)
                        .unwrap(),
                    "foreign-keys" => inner
                        .connection
                        .pragma_update(None, "foreign_keys", false)
                        .unwrap(),
                    "synchronous" => inner
                        .connection
                        .pragma_update(None, "synchronous", 0)
                        .unwrap(),
                    "journal" => inner
                        .connection
                        .pragma_update(None, "journal_mode", "DELETE")
                        .unwrap(),
                    _ => unreachable!(),
                }
                inner.connection.total_changes()
            };
            assert!(
                matches!(
                    store.rebind_chat_descriptor(card, &source, &replacement),
                    Err(StoreError::InvalidState(_))
                ),
                "{refusal}"
            );
            assert!(
                store
                    .rebind_chat_descriptor(card, &source, &source)
                    .is_err(),
                "even idempotent return requires admission: {refusal}"
            );
            let inner = store.lock_inner().unwrap();
            assert_eq!(
                inner.connection.total_changes(),
                changes,
                "refusal must not mutate card/hash: {refusal}"
            );
            let stored: String = inner
                .connection
                .query_row(
                    "SELECT content_json FROM cards WHERE card_id=?1",
                    [card.to_string()],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(
                from_json::<crate::chat::Session>("chat card", &stored).unwrap(),
                source
            );
            match refusal {
                "old-schema" => assert_eq!(
                    inner
                        .connection
                        .pragma_query_value::<u32, _>(None, "user_version", |row| row.get(0))
                        .unwrap(),
                    CURRENT_SCHEMA_VERSION - 1
                ),
                "foreign-keys" => assert_eq!(
                    inner
                        .connection
                        .pragma_query_value::<i64, _>(None, "foreign_keys", |row| row.get(0))
                        .unwrap(),
                    0
                ),
                "synchronous" => assert_eq!(
                    inner
                        .connection
                        .pragma_query_value::<i64, _>(None, "synchronous", |row| row.get(0))
                        .unwrap(),
                    0
                ),
                "journal" => assert_eq!(
                    inner
                        .connection
                        .pragma_query_value::<String, _>(None, "journal_mode", |row| row.get(0))
                        .unwrap(),
                    "delete"
                ),
                _ => unreachable!(),
            }
        }
    }

    std::thread_local! {
        // This connection's real busy callback fences a second connection's
        // pending writer; no timing assertion stands in for actual contention.
        static DESCRIPTOR_BUSY_GATE: std::cell::RefCell<Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>> = const { std::cell::RefCell::new(None) };
    }
    fn descriptor_busy_gate(attempt: i32) -> bool {
        if let Some((entered, proceed)) = DESCRIPTOR_BUSY_GATE.with(|gate| gate.borrow_mut().take())
            && (entered.send(()).is_err() || proceed.recv_timeout(Duration::from_secs(5)).is_err())
        {
            return false;
        }
        std::thread::sleep(Duration::from_millis(1));
        attempt < 5000
    }

    #[test]
    fn descriptor_writer_readmits_future_schema_after_actual_second_connection_wait() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("state.sqlite3");
        let (store, card, source, replacement) = descriptor_admission_fixture(&path);
        let observed = store.schema_version().unwrap();
        assert_eq!(observed, CURRENT_SCHEMA_VERSION);
        let changes = store.lock_inner().unwrap().connection.total_changes();
        let mut winner = Connection::open(&path).unwrap();
        configure_connection(&winner, DEFAULT_BUSY_TIMEOUT).unwrap();
        let transaction = winner
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        transaction.execute_batch("CREATE TABLE future_descriptor_owner (evidence TEXT NOT NULL) STRICT; INSERT INTO future_descriptor_owner VALUES ('keep future bytes');").unwrap();
        transaction
            .pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION + 1)
            .unwrap();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (proceed_tx, proceed_rx) = std::sync::mpsc::channel();
        let delayed = std::thread::spawn(move || {
            DESCRIPTOR_BUSY_GATE.with(|gate| *gate.borrow_mut() = Some((entered_tx, proceed_rx)));
            store
                .lock_inner()
                .unwrap()
                .connection
                .busy_handler(Some(descriptor_busy_gate))
                .unwrap();
            let result = store.rebind_chat_descriptor(card, &source, &replacement);
            (store, card, source, result)
        });
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        transaction.commit().unwrap();
        let database_before = std::fs::read(&path).unwrap();
        let wal_path = path.with_file_name("state.sqlite3-wal");
        let wal_before = std::fs::read(&wal_path).unwrap();
        let schema_before: Vec<(String, Option<String>)> = winner
            .prepare("SELECT name, sql FROM sqlite_schema ORDER BY type, name")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        proceed_tx.send(()).unwrap();
        let (store, card, source, result) = delayed.join().unwrap();
        assert!(
            matches!(result, Err(StoreError::UnsupportedSchema {found, supported}) if found == CURRENT_SCHEMA_VERSION + 1 && supported == CURRENT_SCHEMA_VERSION)
        );
        assert!(
            matches!(
                store.rebind_chat_descriptor(card, &source, &source),
                Err(StoreError::UnsupportedSchema { .. })
            ),
            "future schema refuses idempotent return too"
        );
        assert_eq!(
            store.lock_inner().unwrap().connection.total_changes(),
            changes
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            database_before,
            "refusal must not write database bytes"
        );
        assert_eq!(
            std::fs::read(&wal_path).unwrap(),
            wal_before,
            "refusal must not append WAL frames"
        );
        let schema_after: Vec<(String, Option<String>)> = winner
            .prepare("SELECT name, sql FROM sqlite_schema ORDER BY type, name")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(schema_before, schema_after);
        assert_eq!(
            winner
                .query_row("SELECT evidence FROM future_descriptor_owner", [], |row| {
                    row.get::<_, String>(0)
                })
                .unwrap(),
            "keep future bytes"
        );
        let stored: String = winner
            .query_row(
                "SELECT content_json FROM cards WHERE card_id=?1",
                [card.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            from_json::<crate::chat::Session>("chat card", &stored).unwrap(),
            source
        );
    }

    #[test]
    fn codex_resume_normalization_is_transactional_and_ordinary_saves_stay_strict() {
        let directory = tempdir().unwrap();
        let store =
            StateStore::open(directory.path().join("chat.sqlite3"), boot("chat-boot")).unwrap();
        let (mut workspace, mut source) = agent_workspace(crate::agent::Provider::Codex);
        let previous = source
            .terminal
            .as_ref()
            .unwrap()
            .continuity
            .live_proof()
            .unwrap();
        let conversation = source.launch.session_id.take();
        source.proof = Some(previous.clone());
        source.terminal = None;
        source.launch.recipe.arguments = vec!["--remote".into(), "unix://".into()];
        assert!(source.claim_owned_codex_listener(Path::new("/run/test-native"), &previous));
        source.launch.session_id = conversation;
        source.native_continuity = crate::chat::NativeContinuity::Durable {
            provider_version: "0.100.0".into(),
        };
        let card = workspace.cards[0].id;
        workspace.cards[0].kind = CardKind::Chat(source.clone());
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();
        let mut replacement = source.clone();
        replacement.proof.as_mut().unwrap().host_incarnation = "next-daemon".into();
        replacement.launch.recipe.arguments.splice(
            0..0,
            [
                "resume".into(),
                replacement.launch.session_id.clone().unwrap(),
            ],
        );
        workspace.cards[0].kind = CardKind::Chat(replacement.clone());
        assert!(matches!(
            card_refusal(lane.save(&store, &workspace), workspace.cards[0].id),
            StoreError::InvalidState(_)
        ));
        let mut stale = source.clone();
        stale
            .launch
            .recipe
            .environment
            .insert("ACCOUNT_HOME".into(), "/other".into());
        assert!(
            store
                .rebind_chat_upgrade(card, &stale, &replacement)
                .is_err()
        );
        assert_eq!(
            store.load_card(card, None).unwrap().unwrap().kind,
            CardKind::Chat(source.clone())
        );
        store
            .rebind_chat_upgrade(card, &source, &replacement)
            .unwrap();
        store
            .rebind_chat_upgrade(card, &source, &replacement)
            .unwrap();
        lane.save(&store, &workspace).unwrap();
        drop(store);
        let reopened =
            StateStore::open(directory.path().join("chat.sqlite3"), boot("chat-boot")).unwrap();
        assert_eq!(
            reopened.load_card(card, None).unwrap().unwrap().kind,
            CardKind::Chat(replacement)
        );
    }

    #[test]
    fn legacy_and_durable_codex_hundred_panes_save_reopen_across_three_generations() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("migration.sqlite3");
        let boot_id = boot("chat-boot");
        let store = StateStore::open(&path, boot_id.clone()).unwrap();
        let (mut workspace, template) = agent_workspace(crate::agent::Provider::Codex);
        let card_template = workspace.cards[0].clone();
        let proof = template
            .terminal
            .as_ref()
            .unwrap()
            .continuity
            .live_proof()
            .unwrap();
        workspace.cards.clear();
        for index in 0..100 {
            let mut source = template.clone();
            source.id = TerminalId::new();
            source.proof = Some(proof.clone());
            source.terminal = None;
            source.launch.session_id = None;
            source.launch.recipe.arguments = vec![
                "--remote".into(),
                "unix://".into(),
                "--model".into(),
                "fixture-luna".into(),
            ];
            source.launch.recipe.environment.insert(
                "CODEX_HOME".into(),
                format!(
                    "/fixture/{}/account-{index}",
                    if index % 2 == 0 { "system" } else { "managed" }
                ),
            );
            source
                .launch
                .recipe
                .unset_environment
                .insert("OPENAI_API_KEY".into());
            assert!(source.claim_owned_codex_listener(Path::new("/fixture/listeners"), &proof));
            source.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
            if index % 3 == 0 {
                source.native_continuity = crate::chat::NativeContinuity::Durable {
                    provider_version: "0.162.0".into(),
                };
            }
            if index % 5 == 0 {
                let mut terminal = template.terminal.clone().unwrap();
                terminal.id = source.id;
                terminal.launch = source.launch.terminal_recipe().unwrap();
                source.terminal = Some(terminal);
            }
            let mut card = card_template.clone();
            card.id = CardId::new();
            card.kind = CardKind::Chat(source);
            workspace
                .chat_drafts
                .insert(card.id, format!("Unsent draft for pane {index}"));
            workspace.cards.push(card);
        }
        workspace.focused = Some(workspace.cards[0].id);
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();
        for generation in 1..=3 {
            for card in &mut workspace.cards {
                let CardKind::Chat(source) = &card.kind else {
                    unreachable!()
                };
                let mut replacement = source.clone();
                replacement.proof.as_mut().unwrap().host_incarnation =
                    format!("migration-{generation}").into();
                if let Some(terminal) = replacement.terminal.as_mut() {
                    terminal.continuity = TerminalContinuity::Live {
                        host_session_id: proof.host_session_id.clone(),
                        boot_id: proof.boot_id.clone(),
                        host_incarnation: format!("migration-{generation}").into(),
                    };
                }
                assert!(crate::chat::is_upgrade_recovery(source, &replacement));
                store
                    .rebind_chat_upgrade(card.id, source, &replacement)
                    .unwrap();
                card.kind = CardKind::Chat(replacement);
            }
            lane.save(&store, &workspace).unwrap();
            let reopened = StateStore::open(&path, boot_id.clone()).unwrap();
            let restored = reopened
                .load_workspace(workspace.id, None)
                .unwrap()
                .unwrap();
            assert_eq!(restored.cards.len(), 100);
            assert_eq!(restored.chat_drafts, workspace.chat_drafts);
            for (expected, actual) in workspace.cards.iter().zip(&restored.cards) {
                assert_eq!(actual.kind, expected.kind);
            }
        }
    }

    #[test]
    fn authenticated_upgrade_identity_learning_is_transactional_and_keeps_pair_and_account_exact() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("identity-learning.sqlite3");
        let store = StateStore::open(&path, boot("chat-boot")).unwrap();
        let (mut workspace, mut source) = agent_workspace(crate::agent::Provider::Codex);
        source.proof = source.terminal.as_ref().unwrap().continuity.live_proof();
        let conversation = source.launch.session_id.take().unwrap();
        let mut replacement = source.clone();
        replacement.launch.session_id = Some(conversation);
        replacement.proof.as_mut().unwrap().host_incarnation = "learned-daemon".into();
        let proof = replacement.proof.as_ref().unwrap();
        replacement.terminal.as_mut().unwrap().continuity = TerminalContinuity::Live {
            host_session_id: proof.host_session_id.clone(),
            boot_id: proof.boot_id.clone(),
            host_incarnation: proof.host_incarnation.clone(),
        };
        assert!(!crate::chat::is_upgrade_recovery(&source, &replacement));
        assert!(crate::chat::is_upgrade_identity_learning(
            &source,
            &replacement
        ));
        let card = workspace.cards[0].id;
        workspace.cards[0].kind = CardKind::Chat(source.clone());
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();
        for mutation in 0..9 {
            let mut changed = replacement.clone();
            match mutation {
                0 => {
                    changed
                        .launch
                        .recipe
                        .environment
                        .insert("CODEX_HOME".into(), "/different-account".into());
                }
                1 => {
                    changed
                        .launch
                        .recipe
                        .unset_environment
                        .insert("CHANGED_SETTING".into());
                }
                2 => changed
                    .launch
                    .recipe
                    .arguments
                    .push("--different-options".into()),
                3 => changed.launch.recipe.working_directory = "/different-project".into(),
                4 => changed.proof = source.proof.clone(),
                5 => changed.proof.as_mut().unwrap().boot_id = boot("another-boot"),
                6 => changed.terminal.as_mut().unwrap().resume_hint = Some("another-thread".into()),
                7 => changed
                    .terminal
                    .as_mut()
                    .unwrap()
                    .launch
                    .arguments
                    .push("--different-listener".into()),
                _ => changed.terminal.as_mut().unwrap().id = TerminalId::new(),
            }
            assert!(
                !crate::chat::is_upgrade_identity_learning(&source, &changed),
                "mutation {mutation}"
            );
            assert!(store.rebind_chat_upgrade(card, &source, &changed).is_err());
        }
        workspace.cards[0].kind = CardKind::Chat(replacement.clone());
        assert!(
            matches!(
                card_refusal(lane.save(&store, &workspace), workspace.cards[0].id),
                StoreError::InvalidState(_)
            ),
            "ordinary save cannot learn a paired upgrade identity"
        );
        store
            .rebind_chat_upgrade(card, &source, &replacement)
            .unwrap();
        lane.save(&store, &workspace).unwrap();
        drop(store);
        let reopened = StateStore::open(path, boot("chat-boot")).unwrap();
        assert_eq!(
            reopened.load_card(card, None).unwrap().unwrap().kind,
            CardKind::Chat(replacement)
        );
    }

    #[test]
    fn upgrade_recovery_requires_exact_lineage_and_keeps_snapshots_strict() {
        let directory = tempdir().unwrap();
        let store =
            StateStore::open(directory.path().join("chat.sqlite3"), boot("chat-boot")).unwrap();
        let (mut workspace, mut source) = agent_workspace(crate::agent::Provider::Omp);
        source.proof = source.terminal.as_ref().unwrap().continuity.live_proof();
        source.terminal = None;
        let card = workspace.cards[0].id;
        workspace.cards[0].kind = CardKind::Chat(source.clone());
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();

        // Restarting the same provider conversation with its issued recipe
        // remains an ordinary save; an explicit upgrade still preserves its known ID.
        source.proof.as_mut().unwrap().host_incarnation = "second-daemon".into();
        workspace.cards[0].kind = CardKind::Chat(source.clone());
        lane.save(&store, &workspace).unwrap();
        let mut replacement = source.clone();
        replacement.proof.as_mut().unwrap().host_incarnation = "third-daemon".into();
        let mut wrong_thread = replacement.clone();
        wrong_thread.launch.session_id = Some("00000000-0000-4000-8000-000000000002".into());
        workspace.cards[0].kind = CardKind::Chat(wrong_thread.clone());
        assert!(matches!(
            card_refusal(lane.save(&store, &workspace), workspace.cards[0].id),
            StoreError::InvalidState(_)
        ));
        assert!(
            store
                .rebind_chat_upgrade(card, &source, &wrong_thread)
                .is_err()
        );
        assert_eq!(
            store.load_card(card, None).unwrap().unwrap().kind,
            CardKind::Chat(source.clone())
        );
        workspace.cards[0].kind = CardKind::Chat(replacement.clone());
        for altered in 0..8 {
            let mut refused = replacement.clone();
            match altered {
                0 => refused.id = TerminalId::new(),
                1 => refused.launch.provider = crate::agent::Provider::Claude,
                2 => refused.launch.recipe.program = "other-provider".into(),
                3 => {
                    refused
                        .launch
                        .recipe
                        .environment
                        .insert("ACCOUNT_HOME".into(), "/other".into());
                }
                4 => refused.proof = None,
                5 => refused.proof = source.proof.clone(),
                6 => refused.launch.session_id = None,
                _ => refused.proof.as_mut().unwrap().host_incarnation = "".into(),
            }
            assert!(
                store.rebind_chat_upgrade(card, &source, &refused).is_err(),
                "alteration {altered}"
            );
        }
        let mut stale = source.clone();
        stale.launch.recipe.arguments.push("--stale".into());
        let mut stale_replacement = replacement.clone();
        stale_replacement.launch.recipe = stale.launch.recipe.clone();
        assert!(
            store
                .rebind_chat_upgrade(card, &stale, &stale_replacement)
                .is_err()
        );
        assert_eq!(
            store.load_card(card, None).unwrap().unwrap().kind,
            CardKind::Chat(source.clone())
        );
        store
            .rebind_chat_upgrade(card, &source, &replacement)
            .unwrap();
        store
            .rebind_chat_upgrade(card, &source, &replacement)
            .unwrap();
        lane.save(&store, &workspace).unwrap();
        let reopened =
            StateStore::open(directory.path().join("chat.sqlite3"), boot("chat-boot")).unwrap();
        assert_eq!(
            reopened.load_card(card, None).unwrap().unwrap().kind,
            CardKind::Chat(replacement)
        );
    }

    #[test]
    fn raw_retained_upgrade_rebind_cannot_replace_authenticated_actor_evidence() {
        for known in [false, true] {
            let directory = tempdir().unwrap();
            let store = StateStore::open(
                directory.path().join("retained-upgrade.sqlite3"),
                boot("chat-boot"),
            )
            .unwrap();
            let (mut workspace, mut source) = agent_workspace(crate::agent::Provider::Claude);
            source.proof = source.terminal.as_ref().unwrap().continuity.live_proof();
            source.terminal = None;
            source.launch.recipe.arguments.clear();
            if !known {
                source.launch.session_id = None;
            }
            source.native_continuity =
                crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
            let card = workspace.cards[0].id;
            workspace.cards[0].kind = CardKind::Chat(source.clone());
            workspace
                .chat_drafts
                .insert(card, "Keep this unsent draft".into());
            let mut lane = SaveLane::default();
            lane.save(&store, &workspace).unwrap();
            for learn_or_replace in [false, true] {
                let mut replacement = source.clone();
                replacement.proof.as_mut().unwrap().host_incarnation = "successor".into();
                if learn_or_replace {
                    replacement.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
                }
                assert!(
                    store
                        .rebind_chat_upgrade(card, &source, &replacement)
                        .is_err(),
                    "descriptor-only rebind must require the authenticated retained witness"
                );
                assert_eq!(
                    store.load_card(card, None).unwrap().unwrap().kind,
                    CardKind::Chat(source.clone())
                );
                assert_eq!(
                    store
                        .load_workspace(workspace.id, None)
                        .unwrap()
                        .unwrap()
                        .chat_drafts,
                    workspace.chat_drafts,
                    "a refused transition preserves the committed draft"
                );
            }
        }
    }

    #[test]
    fn account_recovery_rebinds_only_the_exact_saved_conversation() {
        let directory = tempdir().unwrap();
        let store =
            StateStore::open(directory.path().join("chat.sqlite3"), boot("chat-boot")).unwrap();
        let (mut workspace, mut source) = agent_workspace(crate::agent::Provider::Codex);
        source.proof = source.terminal.as_ref().unwrap().continuity.live_proof();
        source.terminal = None;
        source
            .launch
            .recipe
            .environment
            .insert("CODEX_HOME".into(), "/accounts/removed".into());
        let card = workspace.cards[0].id;
        workspace.cards[0].kind = CardKind::Chat(source.clone());
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();
        let mut replacement = source.clone();
        replacement.id = TerminalId::new();
        replacement
            .launch
            .recipe
            .environment
            .insert("CODEX_HOME".into(), "/accounts/selected".into());
        replacement.launch.recipe.unset_environment.extend(
            crate::account::credential_overrides(crate::agent::Provider::Codex)
                .iter()
                .map(|name| (*name).to_owned()),
        );
        workspace.cards[0].kind = CardKind::Chat(replacement.clone());
        assert!(
            matches!(
                card_refusal(lane.save(&store, &workspace), workspace.cards[0].id),
                StoreError::InvalidState(_)
            ),
            "ordinary snapshots cannot rebind an account"
        );
        for altered in 0..5 {
            let mut refused = replacement.clone();
            match altered {
                0 => refused.launch.session_id = Some("different-conversation".into()),
                1 => refused.proof = None,
                2 => refused
                    .launch
                    .recipe
                    .arguments
                    .push("--different-option".into()),
                3 => refused.launch.provider = crate::agent::Provider::Claude,
                _ => {
                    refused
                        .launch
                        .recipe
                        .environment
                        .insert("OPENAI_API_KEY".into(), "fixture".into());
                }
            }
            assert!(store.rebind_chat_account(card, &source, &refused).is_err());
        }
        let mut stale = source.clone();
        stale
            .launch
            .recipe
            .environment
            .insert("OTHER".into(), "stale".into());
        let mut stale_replacement = replacement.clone();
        stale_replacement
            .launch
            .recipe
            .environment
            .insert("OTHER".into(), "stale".into());
        assert!(
            store
                .rebind_chat_account(card, &stale, &stale_replacement)
                .is_err()
        );
        assert_eq!(
            store.load_card(card, None).unwrap().unwrap().kind,
            CardKind::Chat(source.clone())
        );
        store
            .rebind_chat_account(card, &source, &replacement)
            .unwrap();
        store
            .rebind_chat_account(card, &source, &replacement)
            .unwrap();
        lane.save(&store, &workspace).unwrap();
        let reopened =
            StateStore::open(directory.path().join("chat.sqlite3"), boot("chat-boot")).unwrap();
        assert_eq!(
            reopened.load_card(card, None).unwrap().unwrap().kind,
            CardKind::Chat(replacement)
        );
    }

    /// A window that follows a shared view takes the conversation another
    /// client started in a chat card's place, begun or not, through an
    /// explicit adoption of exactly the conversation it last saved (#2176).
    #[test]
    fn a_chat_card_adopts_the_conversation_its_shared_view_started() {
        let directory = tempdir().unwrap();
        let store =
            StateStore::open(directory.path().join("chat.sqlite3"), boot("chat-boot")).unwrap();
        let (mut workspace, begun) = agent_workspace(crate::agent::Provider::Claude);
        let draft = crate::chat::Session {
            native_continuity: Default::default(),
            owned_codex_listener: None,
            id: TerminalId::new(),
            launch: crate::chat::Launch {
                session_id: None,
                ..begun.launch.clone()
            },
            proof: None,
            terminal: None,
        };
        assert!(draft.is_unstarted());
        let card = workspace.cards[0].id;
        workspace.cards[0].kind = CardKind::Chat(draft.clone());
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();

        let started = crate::chat::Session {
            id: TerminalId::new(),
            launch: crate::chat::Launch {
                session_id: Some(uuid::Uuid::new_v4().to_string()),
                ..draft.launch.clone()
            },
            ..draft.clone()
        };
        workspace.cards[0].kind = CardKind::Chat(started.clone());
        // On its own, the snapshot showing it is a re-pointed card.
        assert!(matches!(
            card_refusal(lane.save(&store, &workspace), card),
            StoreError::InvalidState(_)
        ));
        // Only from the conversation this store holds.
        assert!(matches!(
            store.adopt_chat_identity(card, TerminalId::new(), &started),
            Err(StoreError::InvalidState(_))
        ));
        let mut invalid = started.clone();
        invalid.terminal = begun.terminal.clone();
        assert!(matches!(
            store.adopt_chat_identity(card, draft.id, &invalid),
            Err(StoreError::InvalidState(_))
        ));
        store.adopt_chat_identity(card, draft.id, &started).unwrap();
        // Retried, or already reached through this window's own writes.
        store.adopt_chat_identity(card, draft.id, &started).unwrap();
        lane.save(&store, &workspace).unwrap();
        assert_eq!(
            store.load_card(card, None).unwrap().unwrap().kind,
            CardKind::Chat(started)
        );
    }

    /// A chat card takes a new provider, account, or conversation only through
    /// explicit replacement, never through an ordinary workspace snapshot.
    #[test]
    fn a_chat_card_takes_a_new_conversation_only_through_its_replacement() {
        let directory = tempdir().unwrap();
        let store =
            StateStore::open(directory.path().join("chat.sqlite3"), boot("chat-boot")).unwrap();
        let (mut workspace, begun) = agent_workspace(crate::agent::Provider::Codex);
        let source = begun.terminal.clone().unwrap();
        let proof = source.continuity.live_proof();
        let fresh = |provider: crate::agent::Provider, id: TerminalId, home: Option<&str>| {
            let mut recipe = begun.launch.recipe.clone();
            recipe.program = provider.executable().into();
            recipe.arguments.clear();
            if let Some(home) = home {
                recipe
                    .environment
                    .insert("CLAUDE_CONFIG_DIR".into(), home.into());
            }
            crate::chat::Session {
                native_continuity: Default::default(),
                owned_codex_listener: None,
                id,
                launch: crate::chat::Launch {
                    provider,
                    recipe,
                    session_id: None,
                    draft_model: None,
                },
                proof: None,
                terminal: None,
            }
        };
        // A thread the daemon started already names its conversation, which
        // is why the store cannot tell on its own that it is empty.
        let started = |session: &crate::chat::Session| crate::chat::Session {
            launch: crate::chat::Launch {
                session_id: Some(uuid::Uuid::new_v4().to_string()),
                ..session.launch.clone()
            },
            proof: proof.clone(),
            ..session.clone()
        };
        let codex = started(&fresh(
            crate::agent::Provider::Codex,
            TerminalId::new(),
            None,
        ));
        let card = workspace.cards[0].id;
        workspace.cards[0].kind = CardKind::Chat(codex.clone());
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();

        // Another provider under the same identity.
        let claude = fresh(crate::agent::Provider::Claude, codex.id, None);
        workspace.cards[0].kind = CardKind::Chat(claude.clone());
        assert!(matches!(
            card_refusal(lane.save(&store, &workspace), workspace.cards[0].id),
            StoreError::InvalidState(_)
        ));
        store
            .replace_chat_identity(card, codex.id, &claude)
            .unwrap();
        // A retried replacement that already landed is not an error.
        store
            .replace_chat_identity(card, codex.id, &claude)
            .unwrap();
        lane.save(&store, &workspace).unwrap();
        // The new thread then names its conversation through the proof check.
        let claude = started(&claude);
        workspace.cards[0].kind = CardKind::Chat(claude.clone());
        lane.save(&store, &workspace).unwrap();

        // Another account, which also renews the identity.
        let managed = fresh(
            crate::agent::Provider::Claude,
            TerminalId::new(),
            Some("/accounts/claude/a"),
        );
        assert!(matches!(
            store.replace_chat_identity(card, TerminalId::new(), &managed),
            Err(StoreError::InvalidState(_))
        ));
        // Only a conversation that has not begun takes a card's place: a
        // replacement cannot smuggle in a native session the proof check
        // would have refused.
        assert!(matches!(
            store.replace_chat_identity(card, claude.id, &started(&managed)),
            Err(StoreError::InvalidState(_))
        ));
        store
            .replace_chat_identity(card, claude.id, &managed)
            .unwrap();
        workspace.cards[0].kind = CardKind::Chat(managed.clone());
        lane.save(&store, &workspace).unwrap();
        assert_eq!(
            store.load_card(card, None).unwrap().unwrap().kind,
            CardKind::Chat(managed.clone())
        );
        // What the next launch restores is the new conversation.
        drop(store);
        let reopened =
            StateStore::open(directory.path().join("chat.sqlite3"), boot("chat-boot")).unwrap();
        assert_eq!(
            reopened.load_card(card, None).unwrap().unwrap().kind,
            CardKind::Chat(managed.clone())
        );

        // A replacement never gives a card a source it did not have.
        let mut paired = fresh(crate::agent::Provider::Claude, managed.id, None);
        paired.terminal = Some(source);
        assert!(matches!(
            reopened.replace_chat_identity(card, managed.id, &paired),
            Err(StoreError::InvalidState(_))
        ));
    }

    /// A chat that has not begun has only launch options to change: its
    /// account, model or permissions. A snapshot saves those over the stored
    /// draft like any other pane edit, together with the rest of the window,
    /// while a started conversation and the draft's own identity stay fenced.
    #[test]
    fn an_unstarted_chat_saves_new_launch_options_with_the_window() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("chat.sqlite3");
        let store = StateStore::open(&database, boot("chat-boot")).unwrap();
        let (mut workspace, begun) = agent_workspace(crate::agent::Provider::Claude);
        let mut draft = begun.clone();
        draft.id = TerminalId::new();
        draft.launch.recipe.arguments.clear();
        draft
            .launch
            .recipe
            .environment
            .insert("CLAUDE_CONFIG_DIR".into(), "/accounts/claude/a".into());
        draft.launch.session_id = None;
        draft.proof = None;
        draft.terminal = None;
        assert!(draft.is_unstarted());
        let mut sibling = workspace.cards[0].clone();
        sibling.id = CardId::new();
        sibling.title = "sibling".into();
        workspace.cards[0].kind = CardKind::Chat(draft.clone());
        workspace.cards.push(sibling);
        let card = workspace.cards[0].id;
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();

        let mut retargeted = draft.clone();
        retargeted
            .launch
            .recipe
            .environment
            .insert("CLAUDE_CONFIG_DIR".into(), "/accounts/claude/b".into());
        crate::chat::apply_claude_permission_mode(&mut retargeted.launch.recipe, "plan");
        retargeted
            .launch
            .recipe
            .arguments
            .extend(["--model".into(), "fixture-model".into()]);
        workspace.cards[0].kind = CardKind::Chat(retargeted.clone());
        workspace.cards[1].title = "sibling renamed".into();
        workspace.focused = Some(workspace.cards[1].id);
        lane.save(&store, &workspace).unwrap();
        drop(store);
        let reopened = StateStore::open(&database, boot("chat-boot")).unwrap();
        let saved = reopened
            .load_workspace(workspace.id, None)
            .unwrap()
            .unwrap();
        assert_eq!(saved.cards[0].kind, CardKind::Chat(retargeted.clone()));
        assert_eq!(saved.cards[1].title, "sibling renamed");
        assert_eq!(saved.focused, Some(workspace.cards[1].id));

        // Its identity and provider still change only through replacement.
        let refused = |lane: &mut SaveLane, workspace: &WorkspaceState, session| {
            let mut workspace = workspace.clone();
            workspace.cards[0].kind = CardKind::Chat(session);
            match card_refusal(lane.save(&reopened, &workspace), card) {
                StoreError::InvalidState(violation) => violation.message().to_owned(),
                other => panic!("expected a refused identity, got {other:?}"),
            }
        };
        let renewed = crate::chat::Session {
            id: TerminalId::new(),
            ..retargeted.clone()
        };
        assert!(refused(&mut lane, &workspace, renewed).contains("(identity)"));
        let mut codex = retargeted.clone();
        codex.launch.provider = crate::agent::Provider::Codex;
        assert!(refused(&mut lane, &workspace, codex).contains("(provider)"));

        // Once begun, the conversation keeps the launch it began with: a
        // started descriptor neither takes nor leaves another account.
        let mut started = retargeted.clone();
        started.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        started.proof = begun.terminal.as_ref().unwrap().continuity.live_proof();
        workspace.cards[0].kind = CardKind::Chat(started.clone());
        lane.save(&reopened, &workspace).unwrap();
        let other_account = |mut session: crate::chat::Session| {
            session
                .launch
                .recipe
                .environment
                .insert("CLAUDE_CONFIG_DIR".into(), "/accounts/claude/a".into());
            session
        };
        assert!(
            refused(&mut lane, &workspace, other_account(started.clone()))
                .contains("(launch recipe)")
        );
        assert!(
            refused(&mut lane, &workspace, other_account(retargeted)).contains("(launch recipe)")
        );

        // Closing a pane whose recipe storage refuses stores its tombstone
        // over the recipe storage holds.
        workspace.cards[0].kind = CardKind::Chat(other_account(started.clone()));
        workspace.cards[0].existence = Existence::Closed {
            tombstone: Tombstone {
                operation_id: None,
                closed_at_unix_ms: 785,
                reason: Some("user closed".into()),
            },
        };
        assert!(lane.save(&reopened, &workspace).unwrap().refused.is_empty());
        let closed = reopened.load_card(card, None).unwrap().unwrap();
        assert!(matches!(closed.existence, Existence::Closed { .. }));
        assert_eq!(closed.kind, CardKind::Chat(started));
    }

    /// One pane storage refuses does not strand the rest of its window. The
    /// refused pane keeps exactly what storage held for it while every other
    /// change commits, and the refusal is returned so the writer goes on
    /// reporting the pane. Closing it stores its tombstone.
    #[test]
    fn a_refused_pane_keeps_its_stored_content_while_the_window_saves() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("chat.sqlite3");
        let store = StateStore::open(&database, boot("chat-boot")).unwrap();
        let (mut workspace, begun) = agent_workspace(crate::agent::Provider::Claude);
        let mut draft = begun.clone();
        draft.id = TerminalId::new();
        draft.launch.session_id = None;
        draft.proof = None;
        draft.terminal = None;
        let mut sibling = workspace.cards[0].clone();
        sibling.id = CardId::new();
        workspace.cards[0].kind = CardKind::Chat(draft.clone());
        workspace.cards.push(sibling);
        let (card, sibling) = (workspace.cards[0].id, workspace.cards[1].id);
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();
        let held = store.load_card(card, None).unwrap().unwrap();

        // A conversation re-pointed without its replacement, beside ordinary
        // edits to the window and another pane.
        workspace.cards[0].kind = CardKind::Chat(crate::chat::Session {
            id: TerminalId::new(),
            ..draft.clone()
        });
        workspace.cards[0].title = "re-pointed".into();
        workspace.cards[1].title = "sibling renamed".into();
        workspace.focused = Some(sibling);
        workspace.chat_drafts.insert(card, "unsent text".into());
        let previous = lane.workspace;
        let commit = lane.save(&store, &workspace).unwrap();
        assert!(commit.generation > previous);
        assert_eq!(commit.card_generations[&card], held.generation);
        assert!(matches!(
            commit.refused.as_slice(),
            [StoreError::Card { card: refused, error }]
                if *refused == card
                    && matches!(&**error, StoreError::InvalidState(violation)
                        if violation.message().contains("(identity)"))
        ));
        drop(store);
        let store = StateStore::open(&database, boot("chat-boot")).unwrap();
        assert_eq!(store.load_card(card, None).unwrap().unwrap(), held);
        let saved = store.load_workspace(workspace.id, None).unwrap().unwrap();
        assert_eq!(saved.cards[1].title, "sibling renamed");
        assert_eq!(saved.focused, Some(sibling));
        assert_eq!(saved.chat_drafts[&card], "unsent text");

        // A terminal re-pointed without its relaunch is refused only after
        // its row is written, and the row comes back exactly as stored.
        let kept = store.load_card(sibling, None).unwrap().unwrap();
        let mut repointed = workspace.clone();
        let CardKind::Terminal(terminal) = &mut repointed.cards[1].kind else {
            unreachable!()
        };
        terminal.id = TerminalId::new();
        repointed.cards[1].title = "relaunch renamed".into();
        repointed.chat_drafts.insert(card, "later text".into());
        let commit = lane.save(&store, &repointed).unwrap();
        assert!(matches!(
            commit.refused.as_slice(),
            [StoreError::Card { card, .. }, StoreError::Card { card: other, .. }]
                if (*card, *other) == (workspace.cards[0].id, sibling)
        ));
        assert_eq!(commit.card_generations[&sibling], kept.generation);
        assert_eq!(store.load_card(sibling, None).unwrap().unwrap(), kept);
        let saved = store.load_workspace(workspace.id, None).unwrap().unwrap();
        assert_eq!(saved.chat_drafts[&card], "later text");
        let repeated = lane.save(&store, &repointed).unwrap();
        assert_eq!(repeated.refused.len(), 2);
        assert_eq!(repeated.generation, commit.generation);

        // A card storage never held has nothing to keep, so refusing it still
        // refuses the window.
        let mut unsaved = workspace.clone();
        let mut fresh = unsaved.cards[1].clone();
        fresh.id = CardId::new();
        let CardKind::Terminal(source) = &fresh.kind else {
            unreachable!()
        };
        fresh.kind = CardKind::Chat(crate::chat::Session {
            id: TerminalId::new(),
            terminal: Some(Box::new(source.clone())),
            ..draft.clone()
        });
        let fresh_id = fresh.id;
        unsaved.cards.push(fresh);
        unsaved.cards[1].title = "not saved".into();
        assert!(matches!(
            lane.save(&store, &unsaved),
            Err(StoreError::Card { card, .. }) if card == fresh_id
        ));
        assert_eq!(
            store.load_card(sibling, None).unwrap().unwrap().title,
            "sibling renamed"
        );

        // Closing the refused pane is the remedy, and storage takes it.
        workspace.cards[0].existence = Existence::Closed {
            tombstone: Tombstone {
                operation_id: None,
                closed_at_unix_ms: 784,
                reason: Some("user closed".into()),
            },
        };
        let commit = lane.save(&store, &workspace).unwrap();
        assert!(commit.refused.is_empty());
        assert!(matches!(
            store.load_card(card, None).unwrap().unwrap().existence,
            Existence::Closed { .. }
        ));
    }

    /// A new Codex thread asks for a listener of its own with a bare
    /// `unix://` remote, and the daemon starts it on that thread's socket.
    /// The card is saved before the start completes, so the started thread
    /// must save over it; that used to be refused as a changed launch, which
    /// failed every later save and left the card with no conversation to
    /// restore.
    #[test]
    fn a_new_codex_thread_saves_as_the_daemon_started_it() {
        let directory = tempdir().unwrap();
        let store =
            StateStore::open(directory.path().join("chat.sqlite3"), boot("chat-boot")).unwrap();
        let (mut workspace, begun) = agent_workspace(crate::agent::Provider::Codex);
        let proof = begun.terminal.as_ref().unwrap().continuity.live_proof();
        let mut asked = begun.clone();
        asked.launch.recipe.arguments = vec!["--remote".into(), "unix://".into()];
        asked.launch.session_id = None;
        asked.proof = None;
        asked.terminal = None;
        asked.id = TerminalId::new();
        workspace.cards[0].kind = CardKind::Chat(asked.clone());
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();
        let started = |remote: String| {
            let mut session = asked.clone();
            session.launch.recipe.arguments[1] = remote;
            session.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
            session.proof = proof.clone();
            session
        };
        let daemon_root = directory.path().join("daemon-tmp");
        assert_ne!(daemon_root, std::env::temp_dir());
        let mut own = asked.clone();
        assert!(own.claim_owned_codex_listener(&daemon_root, proof.as_ref().unwrap()));
        own.proof = proof.clone();
        own.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        let mut save = |session: &crate::chat::Session| {
            let mut workspace = workspace.clone();
            workspace.cards[0].kind = CardKind::Chat(session.clone());
            lane.save(&store, &workspace)
        };

        // Any other endpoint is a different launch.
        let elsewhere = crate::chat::Session {
            native_continuity: Default::default(),
            owned_codex_listener: None,
            id: TerminalId::new(),
            ..asked.clone()
        };
        for remote in [
            "unix:///tmp/elsewhere/control.sock".to_owned(),
            format!(
                "unix://{}/cagents-codex-{}/control.sock",
                daemon_root.display(),
                elsewhere.id
            ),
        ] {
            assert!(matches!(
                card_refusal(save(&started(remote)), workspace.cards[0].id),
                StoreError::InvalidState(violation) if violation.message().contains("launch recipe")
            ));
        }
        let mut other_option = own.clone();
        other_option.launch.recipe.arguments.push("--search".into());
        assert!(matches!(
            card_refusal(save(&other_option), workspace.cards[0].id),
            StoreError::InvalidState(_)
        ));

        assert!(own.owns_codex_listener());
        save(&own).unwrap();
        let reopened =
            StateStore::open(directory.path().join("chat.sqlite3"), boot("chat-boot")).unwrap();
        match reopened.load_card(workspace.cards[0].id, None).unwrap() {
            Some(CardState {
                kind: CardKind::Chat(stored),
                ..
            }) => assert_eq!(stored, own),
            other => panic!("the card is stored as the started thread: {other:?}"),
        }
        // Once begun, the thread keeps that endpoint.
        let mut rewound = own.clone();
        rewound.launch.recipe.arguments[1] = "unix://".into();
        assert!(matches!(
            card_refusal(save(&rewound), workspace.cards[0].id),
            StoreError::InvalidState(_)
        ));
        let mut changed_allocator = own.clone();
        changed_allocator
            .owned_codex_listener
            .as_mut()
            .unwrap()
            .allocator
            .host_incarnation = "unrelated".into();
        assert!(matches!(
            card_refusal(save(&changed_allocator), workspace.cards[0].id),
            StoreError::InvalidState(_)
        ));
        let mut next_host = own.clone();
        next_host.proof.as_mut().unwrap().host_incarnation = "next-host".into();
        save(&next_host).unwrap();
    }

    /// Resume conversation reopens a saved Codex thread with a bare `unix://`
    /// remote, and the daemon gives it a listener of its own when no shared
    /// daemon serves it. The started thread saves over the reopened card; any
    /// other change to its launch is still refused.
    #[test]
    fn a_reopened_codex_thread_saves_as_the_daemon_started_it() {
        let directory = tempdir().unwrap();
        let store =
            StateStore::open(directory.path().join("chat.sqlite3"), boot("chat-boot")).unwrap();
        let (mut workspace, begun) = agent_workspace(crate::agent::Provider::Codex);
        let proof = begun.terminal.as_ref().unwrap().continuity.live_proof();
        let mut reopened = begun.clone();
        reopened
            .launch
            .recipe
            .arguments
            .extend(["--remote".into(), "unix://".into()]);
        reopened.proof = None;
        reopened.terminal = None;
        reopened.id = TerminalId::new();
        workspace.cards[0].kind = CardKind::Chat(reopened.clone());
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();
        let mut save = |session: &crate::chat::Session| {
            let mut workspace = workspace.clone();
            workspace.cards[0].kind = CardKind::Chat(session.clone());
            lane.save(&store, &workspace)
        };

        let daemon_root = directory.path().join("daemon-tmp");
        let mut own = reopened.clone();
        assert!(
            own.claim_owned_codex_listener_for_unserved_thread(
                &daemon_root,
                proof.as_ref().unwrap()
            )
        );
        own.proof = proof.clone();
        let mut other_thread = own.clone();
        other_thread.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        assert!(matches!(
            card_refusal(save(&other_thread), workspace.cards[0].id),
            StoreError::InvalidState(_)
        ));
        let mut other_option = own.clone();
        other_option.launch.recipe.arguments.push("--search".into());
        assert!(matches!(
            card_refusal(save(&other_option), workspace.cards[0].id),
            StoreError::InvalidState(violation) if violation.message().contains("launch recipe")
        ));
        save(&own).unwrap();
        let stored =
            StateStore::open(directory.path().join("chat.sqlite3"), boot("chat-boot")).unwrap();
        match stored.load_card(workspace.cards[0].id, None).unwrap() {
            Some(CardState {
                kind: CardKind::Chat(stored),
                ..
            }) => assert_eq!(stored, own),
            other => panic!("the card is stored as the started thread: {other:?}"),
        }
    }

    #[test]
    fn terminal_listener_evidence_survives_legacy_migration_and_restore() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("terminal.sqlite3");
        let store = StateStore::open(&database, boot("chat-boot")).unwrap();
        let (mut workspace, mut chat) = agent_workspace(crate::agent::Provider::Codex);
        let card = workspace.cards[0].id;
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();
        drop(store);
        let connection = Connection::open(&database).unwrap();
        connection
            .execute_batch(
                "ALTER TABLE terminal_recipes DROP COLUMN owned_codex_listener;
                 ALTER TABLE terminal_recipes DROP COLUMN predecessor;
                 DROP TABLE review_cache_files;
                 DROP TABLE review_cache;
                 DROP TABLE returned_chat_queues;
                 PRAGMA user_version = 7;",
            )
            .unwrap();
        drop(connection);
        let store = StateStore::open(&database, boot("chat-boot")).unwrap();
        let restored = store.load_card(card, None).unwrap().unwrap();
        let CardKind::Terminal(legacy) = restored.kind else {
            panic!("terminal")
        };
        assert!(legacy.owned_codex_listener.is_none());
        assert!(legacy.predecessor.is_none());
        let CardKind::Terminal(original) = &workspace.cards[0].kind else {
            panic!("terminal")
        };
        assert_eq!(legacy.launch, original.launch);

        let proof = original.continuity.live_proof().unwrap();
        chat.terminal = None;
        chat.launch.session_id = None;
        chat.launch.recipe.arguments = vec!["--remote".into(), "unix://".into()];
        assert!(chat.claim_owned_codex_listener(&directory.path().join("daemon-tmp"), &proof));
        chat.launch.session_id = Some("77777777-1111-4111-8111-111111111111".into());
        let CardKind::Terminal(terminal) = &mut workspace.cards[0].kind else {
            panic!("terminal")
        };
        terminal.launch = chat.launch.terminal_recipe().unwrap();
        terminal.resume_hint = None;
        terminal.owned_codex_listener = chat.owned_codex_listener.clone();
        lane.save(&store, &workspace).unwrap();
        let restored = store.load_card(card, None).unwrap().unwrap();
        let CardKind::Terminal(restored) = restored.kind else {
            panic!("terminal")
        };
        assert!(restored.owns_codex_listener());
        assert_eq!(restored.owned_codex_listener, chat.owned_codex_listener);
        assert_eq!(store.schema_version().unwrap(), CURRENT_SCHEMA_VERSION);
        let mut corrupt = chat.owned_codex_listener.unwrap();
        corrupt.socket = PathBuf::from("relative.sock");
        store
            .lock_inner()
            .unwrap()
            .connection
            .execute(
                "UPDATE terminal_recipes SET owned_codex_listener = ?1 WHERE card_id = ?2",
                [serde_json::to_string(&corrupt).unwrap(), card.to_string()],
            )
            .unwrap();
        let error = store.load_card(card, None).unwrap_err();
        assert!(matches!(error, StoreError::CorruptRow { .. }));
        assert!(!error.refuses_content());
    }

    #[test]
    fn chat_conversion_rejects_wrong_conversation_and_allows_codex_live_return() {
        let directory = tempdir().unwrap();
        let store =
            StateStore::open(directory.path().join("chat.sqlite3"), boot("chat-boot")).unwrap();
        let (mut workspace, chat) = agent_workspace(crate::agent::Provider::Codex);
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();
        let mut wrong = chat.clone();
        wrong.launch.session_id = Some("88888888-1111-4111-8111-111111111111".into());
        workspace.cards[0].kind = CardKind::Chat(wrong);
        assert!(matches!(
            card_refusal(lane.save(&store, &workspace), workspace.cards[0].id),
            StoreError::InvalidState(_)
        ));
        workspace.cards[0].kind = CardKind::Chat(chat.clone());
        lane.save(&store, &workspace).unwrap();
        let mut wrong = chat.clone();
        wrong.id = TerminalId::new();
        workspace.cards[0].kind = CardKind::Chat(wrong);
        assert!(matches!(
            card_refusal(lane.save(&store, &workspace), workspace.cards[0].id),
            StoreError::InvalidState(_)
        ));
        let terminal = *chat.terminal.unwrap();
        workspace.cards[0].kind = CardKind::Terminal(terminal.clone());
        lane.save(&store, &workspace).unwrap();
        let proof = terminal.continuity.live_proof().unwrap();
        assert_eq!(
            store
                .load_card(workspace.cards[0].id, Some(&proof))
                .unwrap()
                .unwrap()
                .kind,
            CardKind::Terminal(terminal)
        );
    }

    #[test]
    fn a_retained_claude_round_trip_saves_without_a_live_terminal_pair() {
        use crate::{
            agent::Provider, chat::NativeContinuity, model::agent_recovery::resume_recipe,
        };

        let directory = tempdir().unwrap();
        let store =
            StateStore::open(directory.path().join("chat.sqlite3"), boot("chat-boot")).unwrap();
        let (mut workspace, mut chat) = agent_workspace(Provider::Claude);
        let CardKind::Terminal(source) = &mut workspace.cards[0].kind else {
            unreachable!()
        };
        source
            .launch
            .arguments
            .extend(["--permission-mode".into(), "manual".into()]);
        source.launch.environment.extend([
            ("CLAUDE_CONFIG_DIR".into(), "/fixture/claude".into()),
            ("PATH".into(), "/launcher/bin".into()),
        ]);
        let proof = source.continuity.live_proof().unwrap();
        chat.proof = Some(proof.clone());
        chat.launch.recipe = resume_recipe(&source.launch).unwrap();
        chat.launch.recipe.environment.extend([
            ("PATH".into(), "/foreground/bin".into()),
            ("SHELL".into(), "/bin/sh".into()),
        ]);
        chat.terminal = None;
        chat.native_continuity = NativeContinuity::RetainedClaudeActor { protocol: 2 };

        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();
        for mismatch in [
            "thread",
            "daemon",
            "account",
            "directory",
            "permission",
            "prompt",
        ] {
            let mut wrong = chat.clone();
            match mismatch {
                "thread" => wrong.launch.session_id = Some(uuid::Uuid::new_v4().to_string()),
                "daemon" => {
                    wrong.proof.as_mut().unwrap().host_incarnation =
                        crate::model::HostIncarnation::new("other-daemon")
                }
                "account" => {
                    wrong
                        .launch
                        .recipe
                        .environment
                        .insert("CLAUDE_CONFIG_DIR".into(), "/other".into());
                }
                "directory" => wrong.launch.recipe.working_directory = "/other".into(),
                "permission" => wrong.launch.recipe.arguments[1] = "auto".into(),
                "prompt" => wrong.launch.recipe.arguments.push("Another prompt".into()),
                _ => unreachable!(),
            }
            workspace.cards[0].kind = CardKind::Chat(wrong);
            assert!(
                matches!(
                    card_refusal(lane.save(&store, &workspace), workspace.cards[0].id),
                    StoreError::InvalidState(_)
                ),
                "{mismatch}"
            );
        }
        workspace.cards[0].kind = CardKind::Chat(chat.clone());
        let commit = lane.save(&store, &workspace).unwrap();
        assert!(commit.refused.is_empty(), "{:?}", commit.refused);
        assert_eq!(
            store
                .load_card(workspace.cards[0].id, Some(&proof))
                .unwrap()
                .unwrap()
                .kind,
            CardKind::Chat(chat)
        );
    }

    #[test]
    fn a_retained_claude_handoff_saves_after_its_terminal_exit() {
        use crate::{agent::Provider, chat::NativeContinuity, model::TerminalExit};

        let directory = tempdir().unwrap();
        let store =
            StateStore::open(directory.path().join("chat.sqlite3"), boot("chat-boot")).unwrap();
        let (mut workspace, mut chat) = agent_workspace(Provider::Claude);
        let CardKind::Terminal(mut source) = workspace.cards[0].kind.clone() else {
            unreachable!()
        };
        let proof = source.continuity.live_proof().unwrap();
        chat.proof = Some(proof.clone());
        chat.terminal = None;
        chat.native_continuity = NativeContinuity::RetainedClaudeActor { protocol: 2 };
        let mut lane = SaveLane::default();
        assert!(lane.save(&store, &workspace).unwrap().refused.is_empty());

        // Before the daemon answers, the terminal's exit is saved by the window.
        let card = workspace.cards[0].id;
        source.continuity = TerminalContinuity::RelaunchAvailable {
            recipe: source.launch.clone(),
            last_exit: Some(TerminalExit {
                code: Some(0),
                signal: None,
                occurred_at_unix_ms: 1,
            }),
        };
        workspace.cards[0].kind = CardKind::Terminal(source);
        assert!(lane.save(&store, &workspace).unwrap().refused.is_empty());

        let mut other = chat.clone();
        other.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        workspace.cards[0].kind = CardKind::Chat(other);
        assert!(matches!(
            card_refusal(lane.save(&store, &workspace), card),
            StoreError::InvalidState(_)
        ));
        workspace.cards[0].kind = CardKind::Chat(chat.clone());
        assert!(lane.save(&store, &workspace).unwrap().refused.is_empty());
        assert_eq!(
            store.load_card(card, Some(&proof)).unwrap().unwrap().kind,
            CardKind::Chat(chat)
        );
    }

    /// The daemon resumes a Claude chat's terminal under the mode the provider
    /// last confirmed. Refusing that recipe left the window on a terminal
    /// while storage kept the retired chat, for every mode Claude can report.
    #[test]
    fn a_claude_chat_converts_to_its_terminal_under_the_confirmed_permission_mode() {
        for mode in [
            None,
            Some("manual"),
            Some("default"),
            Some("auto"),
            Some("acceptEdits"),
            Some("plan"),
            Some("dontAsk"),
            Some("bypassPermissions"),
        ] {
            let directory = tempdir().unwrap();
            let path = directory.path().join("chat.sqlite3");
            let store = StateStore::open(&path, boot("chat-boot")).unwrap();
            let (mut workspace, chat) = agent_workspace(crate::agent::Provider::Claude);
            workspace.cards[0].kind = CardKind::Chat(chat.clone());
            let mut lane = SaveLane::default();
            lane.save(&store, &workspace).unwrap();

            let recipe = chat
                .launch
                .terminal_recipe_with_permission_mode(mode)
                .unwrap();
            let terminal = TerminalSession {
                owned_codex_listener: None,
                recovery_origin: None,
                predecessor: None,
                id: TerminalId::new(),
                launch: recipe.clone(),
                continuity: TerminalContinuity::RelaunchAvailable {
                    recipe,
                    last_exit: None,
                },
                resume_hint: None,
                transcript_path: chat.terminal.as_ref().unwrap().transcript_path.clone(),
            };
            workspace.cards[0].kind = CardKind::Terminal(terminal.clone());
            lane.save(&store, &workspace).unwrap();
            drop(store);

            // A reopen restores the terminal, and the card can go back to
            // chat from it with the mode still in force.
            let store = StateStore::open(&path, boot("chat-boot")).unwrap();
            assert_eq!(
                store
                    .load_card(workspace.cards[0].id, None)
                    .unwrap()
                    .unwrap()
                    .kind,
                CardKind::Terminal(terminal.clone())
            );
            let resumed = terminal.agent_resume_recipe().unwrap();
            assert_eq!(
                mode.is_some(),
                resumed
                    .arguments
                    .windows(2)
                    .any(|pair| pair[0] == "--permission-mode" && Some(pair[1].as_str()) == mode)
            );
            let again = crate::chat::Session {
                native_continuity: Default::default(),
                owned_codex_listener: None,
                id: terminal.id,
                launch: crate::chat::Launch {
                    provider: crate::agent::Provider::Claude,
                    recipe: resumed,
                    session_id: chat.launch.session_id.clone(),
                    draft_model: None,
                },
                proof: None,
                terminal: Some(Box::new(terminal.clone())),
            };
            workspace.cards[0].kind = CardKind::Chat(again.clone());
            lane.save(&store, &workspace).unwrap();

            // The next return carries whatever mode the chat confirmed since.
            let recipe = again
                .launch
                .terminal_recipe_with_permission_mode(Some("plan"))
                .unwrap();
            workspace.cards[0].kind = CardKind::Terminal(TerminalSession {
                id: TerminalId::new(),
                launch: recipe.clone(),
                continuity: TerminalContinuity::RelaunchAvailable {
                    recipe,
                    last_exit: None,
                },
                ..terminal
            });
            lane.save(&store, &workspace).unwrap();
        }
    }

    /// The mode is the only thing a handoff may add to the exact resume.
    #[test]
    fn a_chat_refuses_a_terminal_that_differs_from_its_resume_by_more_than_its_mode() {
        let (workspace, chat) = agent_workspace(crate::agent::Provider::Claude);
        drop(workspace);
        let launch = &chat.launch;
        let confirmed = launch
            .terminal_recipe_with_permission_mode(Some("plan"))
            .unwrap();
        assert!(launch.resumes_in_terminal(&confirmed));
        let mut other_conversation = launch.clone();
        other_conversation.session_id = Some("88888888-1111-4111-8111-111111111111".into());
        let mut extra_argument = confirmed.clone();
        extra_argument
            .arguments
            .splice(0..0, ["--dangerously-skip-permissions".to_owned()]);
        let mut unknown_mode = confirmed.clone();
        *unknown_mode.arguments.last_mut().unwrap() = "anything".into();
        let mut other_directory = confirmed.clone();
        other_directory.working_directory = "/elsewhere".into();
        let mut other_program = confirmed.clone();
        other_program.program = "codex".into();
        let mut other_environment = confirmed.clone();
        other_environment
            .environment
            .insert("CLAUDE_CONFIG_DIR".into(), "/another-account".into());
        for wrong in [
            extra_argument,
            unknown_mode,
            other_directory,
            other_program,
            other_environment,
        ] {
            assert!(!launch.resumes_in_terminal(&wrong), "{wrong:?}");
        }
        assert!(!other_conversation.resumes_in_terminal(&confirmed));

        // Only Claude's terminal takes a mode from the provider.
        let (_, codex) = agent_workspace(crate::agent::Provider::Codex);
        let mut with_mode = codex.launch.terminal_recipe().unwrap();
        with_mode
            .arguments
            .extend(["--permission-mode".into(), "plan".into()]);
        assert!(!codex.launch.resumes_in_terminal(&with_mode));
    }

    /// A native Codex thread returns through a CLI view the daemon opens
    /// under the chat's own identity; refusing it left every later save of
    /// the window failing with "saved state is invalid".
    #[test]
    fn a_native_codex_thread_converts_to_the_cli_view_the_daemon_opened_for_it() {
        // The app records the view as the chat's source before it converts
        // the card, but the writer may coalesce the two into one write.
        for paired_first in [true, false] {
            let directory = tempdir().unwrap();
            let store =
                StateStore::open(directory.path().join("chat.sqlite3"), boot("chat-boot")).unwrap();
            let (mut workspace, paired) = agent_workspace(crate::agent::Provider::Codex);
            let source = paired.terminal.unwrap();
            let proof = source.continuity.live_proof().unwrap();
            let mut native = crate::chat::Session {
                native_continuity: Default::default(),
                owned_codex_listener: None,
                id: TerminalId::new(),
                launch: paired.launch,
                proof: Some(proof.clone()),
                terminal: None,
            };
            native.launch.recipe.arguments = vec!["--remote".into(), "unix://".into()];
            let conversation = native.launch.session_id.take();
            assert!(
                native.claim_owned_codex_listener(&directory.path().join("daemon-tmp"), &proof)
            );
            native.launch.session_id = conversation;
            workspace.cards[0].kind = CardKind::Chat(native.clone());
            let mut lane = SaveLane::default();
            lane.save(&store, &workspace).unwrap();

            let view = TerminalSession {
                owned_codex_listener: native.owned_codex_listener.clone(),
                recovery_origin: None,
                predecessor: None,
                id: native.id,
                launch: native.launch.terminal_recipe().unwrap(),
                transcript_path: None,
                resume_hint: None,
                continuity: source.continuity.clone(),
            };
            let mut other_host = view.clone();
            other_host.continuity = TerminalContinuity::DetachedSameBoot {
                host_session_id: "another-host".into(),
                boot_id: proof.boot_id.clone(),
                host_incarnation: proof.host_incarnation.clone(),
            };
            let mut other_command = view.clone();
            other_command.launch.arguments.push("--yolo".into());
            let mut unproven = view.clone();
            unproven.continuity = TerminalContinuity::RelaunchAvailable {
                recipe: view.launch.clone(),
                last_exit: None,
            };
            for wrong in [other_host, other_command, unproven] {
                workspace.cards[0].kind = CardKind::Terminal(wrong.clone());
                assert!(matches!(
                    card_refusal(lane.save(&store, &workspace), workspace.cards[0].id),
                    StoreError::InvalidState(_)
                ));
                let mut paired = native.clone();
                paired.terminal = Some(Box::new(wrong));
                workspace.cards[0].kind = CardKind::Chat(paired);
                assert!(matches!(
                    card_refusal(lane.save(&store, &workspace), workspace.cards[0].id),
                    StoreError::InvalidState(_)
                ));
            }
            if paired_first {
                let mut paired = native.clone();
                paired.terminal = Some(Box::new(view.clone()));
                workspace.cards[0].kind = CardKind::Chat(paired);
                lane.save(&store, &workspace).unwrap();
            }
            workspace.cards[0].kind = CardKind::Terminal(view.clone());
            lane.save(&store, &workspace).unwrap();
            assert_eq!(
                store
                    .load_card(workspace.cards[0].id, Some(&proof))
                    .unwrap()
                    .unwrap()
                    .kind,
                CardKind::Terminal(view.clone())
            );
            // And the CLI switches back to the chat it came from.
            let mut paired = native.clone();
            paired.terminal = Some(Box::new(view));
            workspace.cards[0].kind = CardKind::Chat(paired.clone());
            lane.save(&store, &workspace).unwrap();
            let restored = store
                .load_card(workspace.cards[0].id, Some(&proof))
                .unwrap()
                .unwrap();
            assert_eq!(restored.kind, CardKind::Chat(paired));
        }
    }

    #[test]
    fn durable_native_adoption_persists_exact_pair_and_refuses_capability_loss() {
        let directory = tempdir().unwrap();
        let store =
            StateStore::open(directory.path().join("native.sqlite3"), boot("chat-boot")).unwrap();
        let (mut workspace, mut chat) = agent_workspace(crate::agent::Provider::Codex);
        let mut terminal = chat.terminal.take().unwrap();
        let proof = terminal.continuity.live_proof().unwrap();
        chat.proof = Some(proof.clone());
        let conversation = chat.launch.session_id.take();
        chat.launch.recipe.arguments = vec!["--remote".into(), "unix://".into()];
        assert!(chat.claim_owned_codex_listener(&directory.path().join("daemon-tmp"), &proof));
        chat.launch.session_id = conversation;
        chat.native_continuity = crate::chat::NativeContinuity::Durable {
            provider_version: "0.157.1".into(),
        };
        terminal.launch = chat.launch.terminal_recipe().unwrap();
        terminal.owned_codex_listener = chat.owned_codex_listener.clone();
        chat.terminal = Some(terminal);
        workspace.cards[0].kind = CardKind::Chat(chat.clone());
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();

        let mut successor = chat.clone();
        let mut next_proof = proof.clone();
        next_proof.host_incarnation = "next-daemon".into();
        successor.proof = Some(next_proof.clone());
        successor.terminal.as_mut().unwrap().continuity = TerminalContinuity::Live {
            host_session_id: next_proof.host_session_id.clone(),
            boot_id: next_proof.boot_id.clone(),
            host_incarnation: next_proof.host_incarnation.clone(),
        };
        workspace.cards[0].kind = CardKind::Chat(successor.clone());
        lane.save(&store, &workspace).unwrap();
        assert_eq!(
            store
                .load_card(workspace.cards[0].id, Some(&next_proof))
                .unwrap()
                .unwrap()
                .kind,
            CardKind::Chat(successor.clone())
        );
        for continuity in [
            crate::chat::NativeContinuity::ReconnectOnly,
            crate::chat::NativeContinuity::Durable {
                provider_version: "0.158.0".into(),
            },
        ] {
            let mut wrong = successor.clone();
            wrong.native_continuity = continuity;
            workspace.cards[0].kind = CardKind::Chat(wrong);
            assert!(matches!(
                card_refusal(lane.save(&store, &workspace), workspace.cards[0].id),
                StoreError::InvalidState(_)
            ));
        }
        let mut wrong = successor.clone();
        wrong
            .terminal
            .as_mut()
            .unwrap()
            .launch
            .arguments
            .push("--yolo".into());
        workspace.cards[0].kind = CardKind::Chat(wrong);
        assert!(matches!(
            card_refusal(lane.save(&store, &workspace), workspace.cards[0].id),
            StoreError::InvalidState(_)
        ));
        assert_eq!(
            store
                .load_card(workspace.cards[0].id, Some(&next_proof))
                .unwrap()
                .unwrap()
                .kind,
            CardKind::Chat(successor)
        );
    }

    #[test]
    fn v4_migration_preserves_populated_terminal_and_browser_children() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("legacy.sqlite3");
        let mut connection = Connection::open(&path).unwrap();
        configure_connection(&connection, DEFAULT_BUSY_TIMEOUT).unwrap();
        let transaction = connection.transaction().unwrap();
        migrate_to_v1(&transaction).unwrap();
        migrate_to_v2(&transaction).unwrap();
        migrate_to_v3(&transaction).unwrap();
        // Use the current writer to populate the fixture, then restore the
        // historical schema before exercising the real migration chain.
        transaction
            .execute_batch(
                "ALTER TABLE terminal_recipes ADD COLUMN recovery_origin TEXT;
                 ALTER TABLE terminal_recipes ADD COLUMN owned_codex_listener TEXT;
                 ALTER TABLE terminal_recipes ADD COLUMN predecessor TEXT;",
            )
            .unwrap();
        let (mut workspace, chat) = agent_workspace(crate::agent::Provider::Omp);
        let mut browser = workspace.cards[0].clone();
        browser.id = CardId::new();
        let url = Url::parse("https://example.com/retained").unwrap();
        browser.kind = CardKind::Browser(BrowserSession {
            id: BrowserId::new(),
            current_url: url.clone(),
            history: vec![url],
            history_index: 0,
            scroll_x: 12.0,
            scroll_y: 90.0,
            fidelity: BrowserRestoreFidelity::HistoryAndScroll,
        });
        workspace.cards.push(browser.clone());
        let commit = save_workspace_transaction(
            &transaction,
            &workspace,
            SnapshotBase {
                workspace: 0,
                cards: &BTreeMap::new(),
            },
            &mut OfferedCards::default(),
            false,
            false,
            &HashMap::new(),
        )
        .unwrap();
        transaction.pragma_update(None, "user_version", 3).unwrap();
        transaction
            .execute_batch(
                "ALTER TABLE terminal_recipes DROP COLUMN recovery_origin;
                 ALTER TABLE terminal_recipes DROP COLUMN owned_codex_listener;
                 ALTER TABLE terminal_recipes DROP COLUMN predecessor;",
            )
            .unwrap();
        transaction.commit().unwrap();
        drop(connection);
        let store = StateStore::open(&path, boot("chat-boot")).unwrap();
        let restored = store.load_workspace(workspace.id, None).unwrap().unwrap();
        assert_eq!(restored.cards[1].kind, browser.kind);
        assert_eq!(
            store
                .load_transcript_metadata(chat.id)
                .unwrap()
                .unwrap()
                .1
                .path,
            chat.terminal
                .as_ref()
                .unwrap()
                .transcript_path
                .clone()
                .unwrap()
        );
        let mut lane = SaveLane {
            workspace: commit.generation,
            cards: commit.card_generations,
        };
        workspace.cards[0].kind = CardKind::Chat(chat.clone());
        lane.save(&store, &workspace).unwrap();
        assert_eq!(
            store
                .load_card(workspace.cards[0].id, None)
                .unwrap()
                .unwrap()
                .kind,
            CardKind::Chat(chat)
        );
    }

    #[test]
    fn v6_migration_preserves_cards_and_admits_utility_panes() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("v5.sqlite3");
        let mut connection = Connection::open(&path).unwrap();
        configure_connection(&connection, DEFAULT_BUSY_TIMEOUT).unwrap();
        let transaction = connection.transaction().unwrap();
        migrate_to_v1(&transaction).unwrap();
        migrate_to_v2(&transaction).unwrap();
        migrate_to_v3(&transaction).unwrap();
        migrate_to_v4(&transaction).unwrap();
        transaction
            .execute_batch(
                "ALTER TABLE terminal_recipes ADD COLUMN recovery_origin TEXT;
                 ALTER TABLE terminal_recipes ADD COLUMN owned_codex_listener TEXT;
                 ALTER TABLE terminal_recipes ADD COLUMN predecessor TEXT;",
            )
            .unwrap();
        let (mut workspace, chat) = agent_workspace(crate::agent::Provider::Omp);
        let mut browser = workspace.cards[0].clone();
        browser.id = CardId::new();
        let url = Url::parse("https://example.com/kept").unwrap();
        browser.kind = CardKind::Browser(BrowserSession {
            id: BrowserId::new(),
            current_url: url.clone(),
            history: vec![url],
            history_index: 0,
            scroll_x: 0.0,
            scroll_y: 40.0,
            fidelity: BrowserRestoreFidelity::HistoryAndScroll,
        });
        workspace.cards.push(browser.clone());
        let commit = save_workspace_transaction(
            &transaction,
            &workspace,
            SnapshotBase {
                workspace: 0,
                cards: &BTreeMap::new(),
            },
            &mut OfferedCards::default(),
            false,
            false,
            &HashMap::new(),
        )
        .unwrap();
        // The v5 table must refuse the new kinds, or this test proves nothing.
        assert!(
            transaction
                .execute(
                    "UPDATE cards SET kind_tag = 'settings' WHERE card_id = ?1",
                    [browser.id.to_string()],
                )
                .is_err()
        );
        transaction.pragma_update(None, "user_version", 5).unwrap();
        transaction
            .execute_batch(
                "ALTER TABLE terminal_recipes DROP COLUMN owned_codex_listener;
                 ALTER TABLE terminal_recipes DROP COLUMN predecessor;",
            )
            .unwrap();
        transaction.commit().unwrap();
        drop(connection);

        let store = StateStore::open(&path, boot("v6-boot")).unwrap();
        assert_eq!(store.schema_version().unwrap(), CURRENT_SCHEMA_VERSION);
        let restored = store.load_workspace(workspace.id, None).unwrap().unwrap();
        assert_eq!(
            restored
                .cards
                .iter()
                .map(|card| card.id)
                .collect::<Vec<_>>(),
            workspace
                .cards
                .iter()
                .map(|card| card.id)
                .collect::<Vec<_>>()
        );
        assert_eq!(restored.cards[1].kind, browser.kind);
        assert_eq!(
            store
                .load_transcript_metadata(chat.id)
                .unwrap()
                .unwrap()
                .1
                .path,
            chat.terminal
                .as_ref()
                .unwrap()
                .transcript_path
                .clone()
                .unwrap()
        );

        let mut lane = SaveLane {
            workspace: commit.generation,
            cards: commit.card_generations,
        };
        for kind in [
            CardKind::Settings,
            CardKind::Accounts,
            CardKind::Automations,
            CardKind::Work,
        ] {
            let mut card = workspace.cards[1].clone();
            card.id = CardId::new();
            card.title = "Utility".into();
            card.kind = kind;
            workspace.cards.push(card);
        }
        lane.save(&store, &workspace).unwrap();
        let restored = store.load_workspace(workspace.id, None).unwrap().unwrap();
        assert_eq!(
            restored
                .cards
                .iter()
                .map(|card| card.kind.clone())
                .skip(2)
                .collect::<Vec<_>>(),
            vec![
                CardKind::Settings,
                CardKind::Accounts,
                CardKind::Automations,
                CardKind::Work
            ]
        );
        let inner = store.lock_inner().unwrap();
        assert!(
            inner
                .connection
                .execute(
                    "UPDATE cards SET kind_tag = 'unknown' WHERE card_id = ?1",
                    [browser.id.to_string()],
                )
                .is_err(),
            "the rebuilt table still checks its kinds"
        );
        let index_count: i64 = inner
            .connection
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'index' AND name = 'cards_workspace_order_idx'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(index_count, 1);
    }

    fn stored_card_row(store: &StateStore, card_id: CardId) -> (i64, i64, Option<i64>) {
        let inner = store.lock_inner().unwrap();
        inner
            .connection
            .query_row(
                "SELECT generation, updated_at_unix_ms, content_hash
                 FROM cards WHERE card_id = ?1",
                [card_id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap()
    }

    fn stored_continuity_json(store: &StateStore, terminal_id: TerminalId) -> String {
        let inner = store.lock_inner().unwrap();
        inner
            .connection
            .query_row(
                "SELECT continuity_json FROM terminal_recipes WHERE terminal_id = ?1",
                [terminal_id.to_string()],
                |row| row.get(0),
            )
            .unwrap()
    }

    #[test]
    fn unchanged_catalog_records_write_no_rows() {
        let directory = tempdir().unwrap();
        let store =
            StateStore::open(directory.path().join("catalog.sqlite3"), boot("catalog")).unwrap();
        let mut project = ProjectState {
            id: ProjectId::new(),
            generation: 0,
            name: "Repository".into(),
            repository: directory.path().join("repository/.git"),
            kind: crate::model::ProjectKind::Git,
            existence: Existence::Open,
        };
        let mut worktree = WorktreeState {
            id: WorktreeId::new(),
            project_id: project.id,
            generation: 0,
            path: directory.path().join("repository"),
            branch: None,
            existence: Existence::Open,
        };
        project.generation = store.save_project(&project).unwrap();
        worktree.generation = store.save_worktree(&worktree).unwrap();
        let before = store.lock_inner().unwrap().connection.total_changes();
        assert_eq!(store.save_project(&project).unwrap(), project.generation);
        assert_eq!(store.save_worktree(&worktree).unwrap(), worktree.generation);
        assert_eq!(
            store.lock_inner().unwrap().connection.total_changes(),
            before
        );

        project.name = "Renamed".into();
        worktree.branch = Some("main".into());
        project.generation = store.save_project(&project).unwrap();
        worktree.generation = store.save_worktree(&worktree).unwrap();
        assert_eq!(store.load_project(project.id).unwrap(), Some(project));
        assert_eq!(store.load_worktree(worktree.id).unwrap(), Some(worktree));
    }

    #[test]
    fn project_kind_migration_preserves_git_and_round_trips_folders() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("state.sqlite3");
        let project = ProjectState {
            id: ProjectId::new(),
            generation: 0,
            name: "Existing repository".into(),
            repository: directory.path().join("repository/.git"),
            kind: crate::model::ProjectKind::Git,
            existence: Existence::Open,
        };
        let store = StateStore::open(&path, boot("before")).unwrap();
        store.save_project(&project).unwrap();
        drop(store);
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch(
                "ALTER TABLE projects DROP COLUMN kind_json;
                 ALTER TABLE terminal_recipes DROP COLUMN owned_codex_listener;
                 ALTER TABLE terminal_recipes DROP COLUMN predecessor;
                 DROP TABLE review_cache_files;
                 DROP TABLE review_cache;
                 DROP TABLE returned_chat_queues;
                 PRAGMA user_version = 6;",
            )
            .unwrap();
        drop(connection);

        let store = StateStore::open(&path, boot("after")).unwrap();
        let restored = store.load_project(project.id).unwrap().unwrap();
        assert_eq!(restored.kind, crate::model::ProjectKind::Git);
        assert_eq!(restored.repository, project.repository);
        let folder = ProjectState {
            id: ProjectId::new(),
            name: "Folder".into(),
            repository: directory.path().join("plain"),
            kind: crate::model::ProjectKind::Folder,
            ..project
        };
        store.save_project(&folder).unwrap();
        drop(store);
        let store = StateStore::open(&path, boot("restored")).unwrap();
        assert_eq!(
            store.load_project(folder.id).unwrap().unwrap().kind,
            crate::model::ProjectKind::Folder
        );
        assert!(
            store
                .list_projects()
                .unwrap()
                .iter()
                .any(|project| project.id == folder.id
                    && project.kind == crate::model::ProjectKind::Folder)
        );
    }

    #[test]
    fn store_creates_new_storage_with_private_modes() {
        let root = tempdir().unwrap();
        let directory = root.path().join("new-storage");
        let path = directory.join("state.sqlite3");

        let _store = StateStore::open(&path, boot("boot-new-private")).unwrap();

        assert_eq!(
            fs::metadata(&directory).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn store_migrates_existing_storage_to_private_modes() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("state.sqlite3");
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch("CREATE TABLE existing_data (value INTEGER);")
            .unwrap();
        drop(connection);
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

        let _store = StateStore::open(&path, boot("boot-private")).unwrap();

        assert_eq!(
            fs::metadata(directory.path()).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        for suffix in ["-wal", "-shm"] {
            let sidecar = sqlite_sidecar_path(&path, suffix);
            if sidecar.exists() {
                assert_eq!(
                    fs::metadata(sidecar).unwrap().permissions().mode() & 0o777,
                    0o600
                );
            }
        }
    }

    #[test]
    fn store_rejects_database_and_sidecar_symlinks() {
        let directory = tempdir().unwrap();
        let target = directory.path().join("target.sqlite3");
        drop(Connection::open(&target).unwrap());
        let database_link = directory.path().join("database-link.sqlite3");
        symlink(&target, &database_link).unwrap();

        assert!(matches!(
            StateStore::open(&database_link, boot("boot-link")),
            Err(StoreError::Io(error)) if error.kind() == io::ErrorKind::PermissionDenied
        ));

        let path = directory.path().join("state.sqlite3");
        drop(Connection::open(&path).unwrap());
        let victim = directory.path().join("victim");
        fs::write(&victim, b"unchanged").unwrap();
        symlink(&victim, sqlite_sidecar_path(&path, "-wal")).unwrap();

        assert!(matches!(
            StateStore::open(&path, boot("boot-sidecar-link")),
            Err(StoreError::Io(error)) if error.kind() == io::ErrorKind::PermissionDenied
        ));
        assert_eq!(fs::read(&victim).unwrap(), b"unchanged");
    }

    #[test]
    fn store_rejects_symlinked_storage_directory() {
        let directory = tempdir().unwrap();
        let real = directory.path().join("real");
        fs::create_dir(&real).unwrap();
        let linked = directory.path().join("linked");
        symlink(&real, &linked).unwrap();

        assert!(matches!(
            StateStore::open(linked.join("state.sqlite3"), boot("boot-directory-link")),
            Err(StoreError::Io(error)) if error.kind() == io::ErrorKind::PermissionDenied
        ));
    }

    #[test]
    fn migration_is_transactional_and_reaches_current_version() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("state.sqlite3");
        let mut connection = Connection::open(&path).unwrap();
        configure_connection(&connection, DEFAULT_BUSY_TIMEOUT).unwrap();
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        migrate_to_v1(&transaction).unwrap();
        transaction.pragma_update(None, "user_version", 1).unwrap();
        transaction.commit().unwrap();
        drop(connection);

        let store = StateStore::open(&path, boot("boot-a")).unwrap();
        assert_eq!(store.schema_version().unwrap(), CURRENT_SCHEMA_VERSION);
        let inner = store.lock_inner().unwrap();
        let index_count: i64 = inner
            .connection
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'index' AND name = 'cards_workspace_order_idx'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(index_count, 1);
        let hash_columns: i64 = inner
            .connection
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('cards') WHERE name = 'content_hash'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(hash_columns, 1);
    }

    #[test]
    fn workspace_round_trip_derives_runtime_observations() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("state.sqlite3");
        let boot_id = boot("boot-a");
        let store = StateStore::open(&path, boot_id.clone()).unwrap();
        let mut workspace = workspace_with_terminal(&boot_id);
        let browser_card = CardState {
            id: CardId::new(),
            generation: 0,
            title: "browser".into(),
            width_fraction: 0.4,
            existence: Existence::Open,
            kind: CardKind::Browser(BrowserSession {
                id: BrowserId::new(),
                current_url: Url::parse("https://example.com/two").unwrap(),
                history: vec![
                    Url::parse("https://example.com/one").unwrap(),
                    Url::parse("https://example.com/two").unwrap(),
                ],
                history_index: 1,
                scroll_x: 12.0,
                scroll_y: 450.0,
                fidelity: BrowserRestoreFidelity::ExactLive,
            }),
        };
        workspace.active_worktree = Some(PathBuf::from("/tmp/worktree-b"));
        workspace
            .worktree_focus
            .insert(PathBuf::from("/tmp/worktree-b"), workspace.cards[0].id);
        workspace.focused = Some(browser_card.id);
        workspace.cards.push(browser_card);
        workspace.project_order = vec![ProjectId::new(), ProjectId::new()];
        let mut lane = SaveLane::default();
        assert_eq!(lane.save(&store, &workspace).unwrap().generation, 1);

        let restored = store.load_workspace(workspace.id, None).unwrap().unwrap();
        assert_eq!(restored.generation, 1);
        assert_eq!(restored.focused, workspace.focused);
        assert_eq!(restored.active_worktree, workspace.active_worktree);
        assert_eq!(restored.worktree_focus, workspace.worktree_focus);
        assert_eq!(restored.project_order, workspace.project_order);
        let CardKind::Browser(browser) = &restored.cards[1].kind else {
            panic!("browser card expected");
        };
        assert_eq!(browser.fidelity, BrowserRestoreFidelity::HistoryAndScroll);
        assert_eq!(browser.history_index, 1);
        assert_eq!(browser.scroll_y, 450.0);

        let card_generations = lane.cards.clone();
        workspace.active_worktree = Some(PathBuf::from("/tmp/empty-worktree"));
        workspace
            .worktree_focus
            .insert(PathBuf::from("/tmp/worktree-b"), workspace.cards[1].id);
        workspace.project_order.reverse();
        let commit = lane.save(&store, &workspace).unwrap();
        assert_eq!(commit.card_generations, card_generations);
        let restored = store.load_workspace(workspace.id, None).unwrap().unwrap();
        assert_eq!(restored.focused, workspace.focused);
        assert_eq!(restored.active_worktree, workspace.active_worktree);
        assert_eq!(restored.worktree_focus, workspace.worktree_focus);
        assert_eq!(restored.project_order, workspace.project_order);
        assert_eq!(restored.generation, 2);
    }

    #[test]
    fn missing_navigation_metadata_restores_legacy_defaults() {
        let directory = tempdir().unwrap();
        let store =
            StateStore::open(directory.path().join("legacy.sqlite3"), boot("boot-a")).unwrap();
        let mut workspace = workspace_with_terminal(&boot("boot-a"));
        workspace.active_worktree = Some(PathBuf::from("/tmp/worktree-b"));
        workspace
            .worktree_focus
            .insert(PathBuf::from("/tmp/worktree-b"), workspace.cards[0].id);
        workspace.project_order = vec![ProjectId::new()];
        let channel_id = ChannelId::new();
        workspace.channels.push(ProjectChannel {
            title_source: Default::default(),
            id: channel_id,
            project_id: workspace.project_order[0],
            title: "Legacy".into(),
            ordinal: 0,
            shared: false,
            cards: vec![workspace.cards[0].id],
            focused: workspace.focused,
            checkout: None,
        });
        workspace.active_channel = Some(channel_id);
        SaveLane::default().save(&store, &workspace).unwrap();
        {
            let inner = store.lock_inner().unwrap();
            inner
                .connection
                .execute(
                    "DELETE FROM metadata WHERE key IN (?1, ?2, ?3, ?4, ?5)",
                    params![
                        format!("workspace:{}:navigation:active_worktree", workspace.id),
                        format!("workspace:{}:navigation:worktree_focus", workspace.id),
                        format!("workspace:{}:navigation:project_order", workspace.id),
                        format!("workspace:{}:navigation:{CHANNELS_FIELD}", workspace.id),
                        format!(
                            "workspace:{}:navigation:{ACTIVE_CHANNEL_FIELD}",
                            workspace.id
                        ),
                    ],
                )
                .unwrap();
        }
        let restored = store.load_workspace(workspace.id, None).unwrap().unwrap();
        assert_eq!(restored.active_worktree, None);
        assert!(restored.worktree_focus.is_empty());
        assert!(restored.project_order.is_empty());
        assert!(restored.channels.is_empty());
        assert_eq!(restored.active_channel, None);
        assert_eq!(restored.cards[0].id, workspace.cards[0].id);
    }

    /// Restores the navigation rows a build from before the rename left on
    /// disk.
    ///
    /// The metadata keys and their JSON are written here by hand, exactly as
    /// the earlier build spelled them, so this fails if the durable
    /// representation ever drifts from what existing installations hold. An
    /// installed workspace has to come back with the same channel identity,
    /// chats, focused chat, title, and selection, and stay savable afterwards.
    #[test]
    fn workspace_stored_before_the_channel_rename_restores_every_channel_field() {
        let directory = tempdir().unwrap();
        let store = StateStore::open(
            directory.path().join("legacy-channels.sqlite3"),
            boot("boot-a"),
        )
        .unwrap();
        let mut workspace = workspace_with_terminal(&boot("boot-a"));
        let planner = workspace.cards[0].id;
        let reader = workspace_with_terminal(&boot("boot-a")).cards.remove(0);
        let reader_id = reader.id;
        workspace.cards.push(reader);
        let project_id = ProjectId::new();
        workspace.project_order = vec![project_id];
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();

        let channel_id = ChannelId::new();
        {
            let mut inner = store.lock_inner().unwrap();
            let transaction = inner.connection.transaction().unwrap();
            set_metadata(
                &transaction,
                &format!("workspace:{}:navigation:threads", workspace.id),
                &format!(
                    r#"[{{"id":"{channel_id}","project_id":"{project_id}","title":"Investigate startup","cards":["{planner}","{reader_id}"],"focused":"{reader_id}"}}]"#
                ),
            )
            .unwrap();
            set_metadata(
                &transaction,
                &format!("workspace:{}:navigation:active_thread", workspace.id),
                &format!("\"{channel_id}\""),
            )
            .unwrap();
            transaction.commit().unwrap();
        }

        let restored = store.load_workspace(workspace.id, None).unwrap().unwrap();
        assert_eq!(restored.active_channel, Some(channel_id));
        assert_eq!(restored.channels.len(), 1);
        assert_eq!(restored.channels[0].id, channel_id);
        assert_eq!(restored.channels[0].project_id, project_id);
        assert_eq!(restored.channels[0].title, "Investigate startup");
        assert_eq!(restored.channels[0].cards, vec![planner, reader_id]);
        assert_eq!(restored.channels[0].focused, Some(reader_id));

        lane.save(&store, &restored).unwrap();
        let stored = {
            let inner = store.lock_inner().unwrap();
            metadata(
                &inner.connection,
                &format!("workspace:{}:navigation:threads", workspace.id),
            )
            .unwrap()
        };
        assert_eq!(
            stored,
            Some(to_json(&restored.channels).unwrap()),
            "saving must keep writing the durable spelling an older build reads"
        );
        let reloaded = store.load_workspace(workspace.id, None).unwrap().unwrap();
        assert_eq!(reloaded.channels, restored.channels);
        assert_eq!(reloaded.active_channel, Some(channel_id));
    }

    #[test]
    fn corrupt_navigation_metadata_is_not_treated_as_missing() {
        let directory = tempdir().unwrap();
        let store =
            StateStore::open(directory.path().join("corrupt.sqlite3"), boot("boot-a")).unwrap();
        let workspace = WorkspaceState::default();
        SaveLane::default().save(&store, &workspace).unwrap();
        for (field, value) in [
            ("active_worktree", "{"),
            ("active_worktree", "42"),
            ("worktree_focus", r#"{"/tmp/worktree-b":"not-a-card-id"}"#),
        ] {
            {
                let mut inner = store.lock_inner().unwrap();
                let transaction = inner.connection.transaction().unwrap();
                set_metadata(
                    &transaction,
                    &format!("workspace:{}:navigation:active_worktree", workspace.id),
                    "null",
                )
                .unwrap();
                set_metadata(
                    &transaction,
                    &format!("workspace:{}:navigation:{field}", workspace.id),
                    value,
                )
                .unwrap();
                transaction.commit().unwrap();
            }
            assert!(matches!(
                store.load_workspace(workspace.id, None),
                Err(StoreError::CorruptRow { .. })
            ));
        }
    }

    #[test]
    fn dirty_shutdown_marks_pending_operations_for_reconciliation() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("state.sqlite3");
        let boot_id = boot("boot-a");
        {
            let store = StateStore::open(&path, boot_id.clone()).unwrap();
            let operation = PendingOperation {
                id: OperationId::new(),
                entity_kind: "card".into(),
                entity_id: CardId::new().to_string(),
                action: "close".into(),
                base_generation: 1,
                payload: serde_json::json!({"reason": "user"}),
                status: PendingOperationStatus::Pending,
                created_at_unix_ms: now_unix_ms(),
                updated_at_unix_ms: now_unix_ms(),
            };
            store.begin_operation(&operation).unwrap();
        }

        let recovered = StateStore::open(&path, boot_id).unwrap();
        assert!(recovered.recovery_report().dirty_shutdown);
        assert_eq!(
            recovered.operations_requiring_reconciliation().unwrap()[0].status,
            PendingOperationStatus::NeedsReconciliation
        );
    }

    /// Only an applied creation gives up its identity; one still unresolved
    /// keeps it, as the lease that stops a second creation racing its effects.
    #[test]
    fn only_an_applied_worktree_creation_is_released() {
        let directory = tempdir().unwrap();
        let store =
            StateStore::open(directory.path().join("state.sqlite3"), boot("boot-a")).unwrap();
        let creation = |entity_id: &str| PendingOperation {
            id: OperationId::new(),
            entity_kind: "worktree_creation".into(),
            entity_id: entity_id.into(),
            action: "create".into(),
            base_generation: 1,
            payload: serde_json::json!({}),
            status: PendingOperationStatus::Pending,
            created_at_unix_ms: now_unix_ms(),
            updated_at_unix_ms: now_unix_ms(),
        };
        let applied = creation("created");
        store.begin_operation(&applied).unwrap();
        store
            .resolve_operation(applied.id, PendingOperationStatus::Applied)
            .unwrap();
        let running = creation("running");
        store.begin_operation(&running).unwrap();

        assert!(store.release_worktree_creation(running.id).is_err());
        assert!(store.begin_operation(&creation("running")).is_err());

        assert!(store.begin_operation(&creation("created")).is_err());
        store.release_worktree_creation(applied.id).unwrap();
        assert!(store.release_worktree_creation(applied.id).is_err());
        store.begin_operation(&creation("created")).unwrap();
    }

    #[test]
    fn stale_workspace_generation_is_rejected() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("state.sqlite3");
        let boot_id = boot("boot-a");
        let store = StateStore::open(&path, boot_id.clone()).unwrap();
        let workspace = workspace_with_terminal(&boot_id);
        let base = BTreeMap::new();
        let stale = SnapshotBase {
            workspace: 0,
            cards: &base,
        };
        store.save_workspace(&workspace, stale).unwrap();
        let error = store.save_workspace(&workspace, stale).unwrap_err();
        assert!(matches!(
            error,
            StoreError::StaleGeneration {
                expected: 0,
                actual: 1,
                ..
            }
        ));
    }

    #[test]
    fn normal_snapshot_cannot_replace_stable_terminal_identity() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("state.sqlite3");
        let boot_id = boot("boot-a");
        let store = StateStore::open(&path, boot_id.clone()).unwrap();
        let workspace = workspace_with_terminal(&boot_id);
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();

        let mut next = store.load_workspace(workspace.id, None).unwrap().unwrap();
        let CardKind::Terminal(session) = &mut next.cards[0].kind else {
            panic!("expected terminal card");
        };
        session.id = TerminalId::new();
        let error = card_refusal(lane.save(&store, &next), next.cards[0].id);

        assert!(matches!(error, StoreError::InvalidState(_)));
    }

    #[test]
    fn explicit_terminal_relaunch_atomically_replaces_identity_and_transcript() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("state.sqlite3");
        let boot_id = boot("boot-a");
        let store = StateStore::open(&path, boot_id.clone()).unwrap();
        let workspace = workspace_with_terminal(&boot_id);
        let card_id = workspace.cards[0].id;
        let CardKind::Terminal(original) = &workspace.cards[0].kind else {
            panic!("expected terminal card");
        };
        let original_id = original.id;
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();

        let replacement_id = TerminalId::new();
        let launch = recipe();
        let replacement = TerminalSession {
            owned_codex_listener: None,
            recovery_origin: Some(original_id),
            predecessor: Some(original_id),
            id: replacement_id,
            launch: launch.clone(),
            transcript_path: Some(PathBuf::from("/tmp/relaunched-transcript")),
            resume_hint: None,
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe: launch,
                last_exit: None,
            },
        };
        store
            .replace_terminal_identity(card_id, original_id, &replacement)
            .unwrap();

        let loaded = store.load_workspace(workspace.id, None).unwrap().unwrap();
        let CardKind::Terminal(loaded_terminal) = &loaded.cards[0].kind else {
            panic!("expected terminal card");
        };
        assert_eq!(loaded_terminal, &replacement);

        let inner = store.lock_inner().unwrap();
        let old_recipe_count: i64 = inner
            .connection
            .query_row(
                "SELECT COUNT(*) FROM terminal_recipes WHERE terminal_id = ?1",
                [original_id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        let old_transcript_count: i64 = inner
            .connection
            .query_row(
                "SELECT COUNT(*) FROM transcript_metadata WHERE terminal_id = ?1",
                [original_id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(old_recipe_count, 0);
        assert_eq!(old_transcript_count, 0);
        drop(inner);

        // The relaunch cleared the card's fingerprint, so this snapshot takes
        // the full write path and re-establishes it.
        assert_eq!(stored_card_row(&store, card_id).2, None);
        lane.save(&store, &loaded).unwrap();
        assert!(stored_card_row(&store, card_id).2.is_some());
    }

    #[test]
    fn recovered_identity_transfers_from_closed_card_without_losing_history() {
        let directory = tempdir().unwrap();
        let boot_id = boot("boot-a");
        let store =
            StateStore::open(directory.path().join("state.sqlite3"), boot_id.clone()).unwrap();
        let mut workspace = workspace_with_terminal(&boot_id);
        let original_card = workspace.cards[0].id;
        let CardKind::Terminal(original) = workspace.cards[0].kind.clone() else {
            panic!();
        };
        let mut history = workspace.cards[0].clone();
        history.id = CardId::new();
        let mut replacement = original.clone();
        replacement.id = TerminalId::new();
        replacement.recovery_origin = Some(original.id);
        replacement.continuity = TerminalContinuity::RelaunchAvailable {
            recipe: replacement.launch.clone(),
            last_exit: None,
        };
        history.kind = CardKind::Terminal(replacement.clone());
        let history_card = history.id;
        workspace.cards.push(history);
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();
        // An open card's identity remains exclusive.
        assert!(
            store
                .replace_terminal_identity(original_card, original.id, &replacement)
                .is_err()
        );
        workspace.cards[1].existence = Existence::Closing {
            operation_id: OperationId::new(),
        };
        lane.save(&store, &workspace).unwrap();
        assert!(
            store
                .replace_terminal_identity(original_card, original.id, &replacement)
                .is_err()
        );
        workspace.cards[1].existence = Existence::Closed {
            tombstone: Tombstone {
                operation_id: None,
                closed_at_unix_ms: 123,
                reason: Some("closed by user".into()),
            },
        };
        lane.save(&store, &workspace).unwrap();
        // A stale source cannot archive or transfer the closed owner's payload.
        assert!(
            store
                .replace_terminal_identity(CardId::new(), original.id, &replacement)
                .is_err()
        );
        assert!(
            store
                .replace_terminal_identity(original_card, TerminalId::new(), &replacement)
                .is_err()
        );
        assert!(
            store
                .lock_inner()
                .unwrap()
                .connection
                .query_row(
                    "SELECT content_json IS NULL FROM cards WHERE card_id = ?1",
                    [history_card.to_string()],
                    |row| row.get::<_, bool>(0),
                )
                .unwrap()
        );
        store
            .save_transcript_metadata(
                replacement.id,
                &TranscriptMetadata {
                    path: replacement.transcript_path.clone().unwrap(),
                    byte_len: 123,
                    durable_offset: 100,
                    updated_at_unix_ms: 42,
                    location: None,
                },
                0,
            )
            .unwrap();
        let transcript_before = store.load_transcript_metadata(replacement.id).unwrap();
        store
            .replace_terminal_identity(original_card, original.id, &replacement)
            .unwrap();
        assert_eq!(
            store
                .load_transcript_metadata(replacement.id)
                .unwrap()
                .map(|(_, metadata)| (metadata.byte_len, metadata.durable_offset)),
            transcript_before.map(|(_, metadata)| (metadata.byte_len, metadata.durable_offset))
        );
        let restored = store.load_workspace(workspace.id, None).unwrap().unwrap();
        assert_eq!(
            restored.cards[0].kind,
            CardKind::Terminal(replacement.clone())
        );
        assert_eq!(
            restored.cards[1].kind,
            CardKind::Terminal(replacement.clone())
        );
        assert_eq!(restored.cards[1].existence, workspace.cards[1].existence);
        workspace.cards[0].kind = CardKind::Terminal(replacement.clone());
        lane.save(&store, &workspace).unwrap();
        // Even after active ownership is released, an old closed snapshot
        // must not reclaim the payload identity or erase its archived history.
        {
            let inner = store.lock_inner().unwrap();
            inner
                .connection
                .execute(
                    "DELETE FROM transcript_metadata WHERE terminal_id = ?1",
                    [replacement.id.to_string()],
                )
                .unwrap();
            inner
                .connection
                .execute(
                    "DELETE FROM terminal_recipes WHERE terminal_id = ?1",
                    [replacement.id.to_string()],
                )
                .unwrap();
        }
        let claimed = store.claimed_transcript_names().unwrap();
        assert!(claimed.complete);
        assert!(claimed.names.contains(&replacement.id.to_string()));
        // Save just the closed card: the active card has been deliberately
        // removed from this fixture's snapshot and becomes a tombstone.
        workspace.cards.remove(0);
        workspace.focused = None;
        lane.save(&store, &workspace).unwrap();
        assert_eq!(
            store.load_card(history_card, None).unwrap().unwrap().kind,
            CardKind::Terminal(replacement)
        );
        let inner = store.lock_inner().unwrap();
        assert_eq!(
            inner
                .connection
                .query_row(
                    "SELECT count(*) FROM terminal_recipes WHERE card_id = ?1",
                    [history_card.to_string()],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
            0
        );
    }

    #[test]
    fn failed_terminal_identity_replacement_leaves_original_payload_intact() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("state.sqlite3");
        let boot_id = boot("boot-a");
        let store = StateStore::open(&path, boot_id.clone()).unwrap();
        let workspace = workspace_with_terminal(&boot_id);
        let card_id = workspace.cards[0].id;
        let CardKind::Terminal(original) = &workspace.cards[0].kind else {
            panic!("expected terminal card");
        };
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();

        let launch = recipe();
        let replacement = TerminalSession {
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            id: TerminalId::new(),
            launch: launch.clone(),
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe: launch,
                last_exit: None,
            },
        };
        let error = store
            .replace_terminal_identity(card_id, TerminalId::new(), &replacement)
            .unwrap_err();
        assert!(matches!(error, StoreError::InvalidState(_)));

        let loaded = store.load_workspace(workspace.id, None).unwrap().unwrap();
        let CardKind::Terminal(loaded_terminal) = &loaded.cards[0].kind else {
            panic!("expected terminal card");
        };
        assert_eq!(loaded_terminal.id, original.id);
        assert_eq!(
            loaded_terminal.transcript_path,
            Some(PathBuf::from("/tmp/transcript"))
        );
    }

    #[test]
    fn missing_terminal_payload_does_not_refuse_identity_replacement() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("state.sqlite3");
        let boot_id = boot("boot-a");
        let store = StateStore::open(&path, boot_id.clone()).unwrap();
        let workspace = workspace_with_terminal(&boot_id);
        let card_id = workspace.cards[0].id;
        let CardKind::Terminal(original) = &workspace.cards[0].kind else {
            panic!("expected terminal card");
        };
        SaveLane::default().save(&store, &workspace).unwrap();
        // Simulate damage outside the validated writer, including the now
        // orphaned transcript row, which normal foreign-key checks forbid.
        let damaged = Connection::open(&path).unwrap();
        damaged.pragma_update(None, "foreign_keys", false).unwrap();
        damaged
            .execute(
                "DELETE FROM terminal_recipes WHERE card_id = ?1",
                [card_id.to_string()],
            )
            .unwrap();
        let mut replacement = original.clone();
        replacement.id = TerminalId::new();
        replacement.continuity = TerminalContinuity::RelaunchAvailable {
            recipe: replacement.launch.clone(),
            last_exit: None,
        };
        let error = store
            .replace_terminal_identity(card_id, original.id, &replacement)
            .unwrap_err();
        assert!(matches!(error, StoreError::CorruptRow { .. }));
        assert!(!error.refuses_content());
    }

    /// Counts how often `body` reports a closed card's final content as
    /// refused, on this thread only.
    fn closed_card_refusals(body: impl FnOnce()) -> usize {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        use tracing::field::{Field, Visit};
        use tracing_subscriber::{Layer, layer::SubscriberExt};

        struct IsRefusal(bool);
        impl Visit for IsRefusal {
            fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                self.0 |= field.name() == "message"
                    && format!("{value:?}").contains("refused a closed card's final content");
            }
        }
        struct Count(Arc<AtomicUsize>);
        impl<S: tracing::Subscriber> Layer<S> for Count {
            fn on_event(
                &self,
                event: &tracing::Event<'_>,
                _: tracing_subscriber::layer::Context<'_, S>,
            ) {
                let mut refusal = IsRefusal(false);
                event.record(&mut refusal);
                if refusal.0 {
                    self.0.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        let seen = Arc::new(AtomicUsize::new(0));
        let subscriber = tracing_subscriber::registry().with(Count(seen.clone()));
        crate::test_tracing::with_thread_subscriber(subscriber, body);
        seen.load(Ordering::Relaxed)
    }

    fn closed_by_user() -> Existence {
        Existence::Closed {
            tombstone: Tombstone {
                operation_id: None,
                closed_at_unix_ms: 1,
                reason: Some("closed by user".into()),
            },
        }
    }

    /// A window offers the cards it closed in every snapshot it saves. One
    /// whose final content storage refused is settled by its tombstone, so
    /// offering it again must neither repeat the write nor the report.
    #[test]
    fn refused_closed_card_content_is_offered_to_storage_once() {
        let directory = tempdir().unwrap();
        let (mut workspace, session) = agent_workspace(crate::agent::Provider::Claude);
        let card = workspace.cards[0].id;
        workspace.cards[0].kind = CardKind::Chat(session.clone());
        let store = StateStore::open(directory.path().join("state.sqlite3"), boot("boot")).unwrap();
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();

        // The card closes holding a conversation storage will not let it
        // become, which is the refusal closing is the remedy for.
        let mut rebound = session.clone();
        rebound.launch.provider = crate::agent::Provider::Codex;
        workspace.cards[0].kind = CardKind::Chat(rebound);
        workspace.cards[0].existence = closed_by_user();
        workspace.focused = None;
        let refusals = closed_card_refusals(|| {
            lane.save(&store, &workspace).unwrap();
        });
        assert_eq!(refusals, 1, "the refusal is reported when it happens");
        let closed = stored_card_row(&store, card);
        let stored = store.load_card(card, None).unwrap().unwrap();
        assert_eq!(stored.existence, closed_by_user());
        assert_eq!(stored.kind, CardKind::Chat(session.clone()));

        // Every later save of the window carries the same closed card.
        let refusals = closed_card_refusals(|| {
            for _ in 0..3 {
                let commit = lane.save(&store, &workspace).unwrap();
                assert_eq!(commit.card_generations[&card], closed.0.cast_unsigned());
            }
        });
        assert_eq!(refusals, 0, "a settled refusal is not attempted again");
        assert_eq!(stored_card_row(&store, card), closed);

        // Different content is a different offer, and is tried on its merits.
        workspace.cards[0].title = "renamed after closing".into();
        let refusals = closed_card_refusals(|| {
            lane.save(&store, &workspace).unwrap();
            lane.save(&store, &workspace).unwrap();
        });
        assert_eq!(
            refusals, 1,
            "a new offer is refused once more, then settled"
        );

        // Content storage accepts is written, and forgets the refusal.
        workspace.cards[0].kind = CardKind::Chat(session.clone());
        let refusals = closed_card_refusals(|| {
            lane.save(&store, &workspace).unwrap();
        });
        assert_eq!(refusals, 0);
        let stored = store.load_card(card, None).unwrap().unwrap();
        assert_eq!(stored.title, "renamed after closing");
        assert!(stored_card_row(&store, card).2.is_some());
    }

    /// A closed card storage never held has no row to tombstone, so the
    /// refusal of its content is the whole outcome and is settled the same way.
    #[test]
    fn refused_closed_card_storage_never_held_is_offered_once() {
        let directory = tempdir().unwrap();
        let (mut workspace, mut session) = agent_workspace(crate::agent::Provider::Claude);
        let card = workspace.cards[0].id;
        // A source terminal that is not the conversation's own is refused
        // whatever storage holds.
        session.id = TerminalId::new();
        workspace.cards[0].kind = CardKind::Chat(session);
        workspace.cards[0].existence = closed_by_user();
        workspace.focused = None;
        let store = StateStore::open(directory.path().join("state.sqlite3"), boot("boot")).unwrap();
        let mut lane = SaveLane::default();

        let refusals = closed_card_refusals(|| {
            for _ in 0..3 {
                let commit = lane.save(&store, &workspace).unwrap();
                assert_eq!(commit.card_generations[&card], 0);
            }
        });
        assert_eq!(refusals, 1);
        assert!(store.load_card(card, None).unwrap().is_none());
    }

    #[test]
    fn omitted_cards_become_tombstones_and_cannot_resurrect() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("state.sqlite3");
        let boot_id = boot("boot-a");
        let store = StateStore::open(&path, boot_id.clone()).unwrap();
        let original = workspace_with_terminal(&boot_id);
        let card_id = original.cards[0].id;
        let mut lane = SaveLane::default();
        lane.save(&store, &original).unwrap();

        let mut next = store.load_workspace(original.id, None).unwrap().unwrap();
        next.cards.clear();
        next.focused = None;
        let commit = lane.save(&store, &next).unwrap();
        assert_eq!(commit.card_generations.get(&card_id), Some(&2));
        let tombstoned = store.load_card(card_id, None).unwrap().unwrap();
        assert!(matches!(tombstoned.existence, Existence::Closed { .. }));

        let mut resurrection = store.load_workspace(original.id, None).unwrap().unwrap();
        let mut old_card = original.cards[0].clone();
        old_card.generation = resurrection.generation;
        resurrection.cards.push(old_card);
        let error = lane.save(&store, &resurrection).unwrap_err();
        assert!(matches!(error, StoreError::InvalidState(_)));
    }

    #[test]
    fn reboot_offers_relaunch_and_never_claims_live_resume() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("state.sqlite3");
        let boot_a = boot("boot-a");
        let workspace = workspace_with_terminal(&boot_a);
        let workspace_id = workspace.id;
        {
            let store = StateStore::open(&path, boot_a.clone()).unwrap();
            SaveLane::default().save(&store, &workspace).unwrap();
            store.shutdown().unwrap();
        }

        let store = StateStore::open(&path, boot("boot-b")).unwrap();
        assert!(store.recovery_report().boot_changed);
        let restored = store.load_workspace(workspace_id, None).unwrap().unwrap();
        let CardKind::Terminal(terminal) = &restored.cards[0].kind else {
            panic!("terminal card expected");
        };
        assert!(matches!(
            terminal.continuity,
            TerminalContinuity::RelaunchAvailable { .. }
        ));
    }

    #[test]
    fn same_boot_live_continuity_requires_complete_matching_host_proof() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("state.sqlite3");
        let boot_id = boot("boot-a");
        let workspace = workspace_with_terminal(&boot_id);
        let workspace_id = workspace.id;
        let store = StateStore::open(&path, boot_id.clone()).unwrap();
        SaveLane::default().save(&store, &workspace).unwrap();

        let without_proof = store.load_workspace(workspace_id, None).unwrap().unwrap();
        let CardKind::Terminal(terminal) = &without_proof.cards[0].kind else {
            panic!("terminal card expected");
        };
        assert!(matches!(
            terminal.continuity,
            TerminalContinuity::DetachedSameBoot { .. }
        ));

        let proof = HostSessionProof {
            host_session_id: HostSessionId::new("session-a"),
            boot_id,
            host_incarnation: HostIncarnation::new("incarnation-a"),
        };
        let with_proof = store
            .load_workspace(workspace_id, Some(&proof))
            .unwrap()
            .unwrap();
        let CardKind::Terminal(terminal) = &with_proof.cards[0].kind else {
            panic!("terminal card expected");
        };
        assert!(matches!(
            terminal.continuity,
            TerminalContinuity::Live { .. }
        ));
    }

    #[test]
    fn recovery_downgrade_cannot_be_masked_by_an_unchanged_card_fingerprint() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("state.sqlite3");
        let boot_id = boot("boot-a");
        let workspace = workspace_with_terminal(&boot_id);
        let workspace_id = workspace.id;
        let card_id = workspace.cards[0].id;
        {
            // Dropped without `shutdown`, so the next open sees a dirty
            // shutdown and downgrades the stored `Live` continuity.
            let store = StateStore::open(&path, boot_id.clone()).unwrap();
            SaveLane::default().save(&store, &workspace).unwrap();
        }

        let store = StateStore::open(&path, boot_id.clone()).unwrap();
        assert!(store.recovery_report().dirty_shutdown);
        assert_eq!(store.recovery_report().terminals_downgraded, 1);
        assert_eq!(
            stored_card_row(&store, card_id).2,
            None,
            "the recovery pass rewrote continuity, so the card fingerprint must \
             no longer claim to describe the stored row"
        );

        // The app reattaches to the same host session, so the restored card
        // carries exactly the `Live` triple the pre-crash snapshot did and
        // fingerprints identically to what storage was last written with.
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new("session-a"),
            boot_id: boot_id.clone(),
            host_incarnation: HostIncarnation::new("incarnation-a"),
        };
        let reattached = store
            .load_workspace(workspace_id, Some(&proof))
            .unwrap()
            .unwrap();
        let CardKind::Terminal(terminal) = &reattached.cards[0].kind else {
            panic!("terminal card expected");
        };
        assert!(matches!(
            terminal.continuity,
            TerminalContinuity::Live { .. }
        ));

        let mut lane = SaveLane {
            workspace: reattached.generation,
            cards: reattached
                .cards
                .iter()
                .map(|card| (card.id, card.generation))
                .collect(),
        };
        lane.save(&store, &reattached).unwrap();

        assert_eq!(
            stored_continuity_json(&store, terminal.id),
            to_json(&terminal.continuity).unwrap(),
            "the snapshot must not be skipped over the downgraded continuity \
             the recovery pass left behind"
        );
    }

    /// One terminal row that no longer decodes must not stop the store from
    /// opening after an unclean shutdown or reboot. The healthy terminal is
    /// still reconciled and restored, the broken one is reported as a lost
    /// card, and its row is left on disk exactly as written.
    #[test]
    fn startup_recovery_isolates_an_unreadable_terminal_row() {
        struct Corruption {
            column: &'static str,
            /// An SQL expression for the stored value.
            value: &'static str,
            reopen_boot: &'static str,
        }
        let cases = [
            Corruption {
                column: "continuity_json",
                value: "'{not json'",
                reopen_boot: "boot-a",
            },
            Corruption {
                column: "recipe_json",
                value: r#"'{"program":7}'"#,
                reopen_boot: "boot-b",
            },
            // SQLite does not check that TEXT is UTF-8.
            Corruption {
                column: "continuity_json",
                value: "CAST(x'7b22ff' AS TEXT)",
                reopen_boot: "boot-a",
            },
        ];
        for case in cases {
            let directory = tempdir().unwrap();
            let path = directory.path().join("state.sqlite3");
            let boot_id = boot("boot-a");
            let mut workspace = workspace_with_terminal(&boot_id);
            let mut broken = workspace.cards[0].clone();
            broken.id = CardId::new();
            broken.title = "broken terminal".into();
            let CardKind::Terminal(terminal) = &mut broken.kind else {
                unreachable!()
            };
            terminal.id = TerminalId::new();
            let broken_terminal = terminal.id;
            workspace.cards.push(broken.clone());
            let healthy = workspace.cards[0].id;
            {
                // Dropped without `shutdown`, so the reopen runs recovery.
                let store = StateStore::open(&path, boot_id.clone()).unwrap();
                SaveLane::default().save(&store, &workspace).unwrap();
            }
            Connection::open(&path)
                .unwrap()
                .execute(
                    &format!(
                        "UPDATE terminal_recipes SET {} = {} WHERE terminal_id = ?1",
                        case.column, case.value
                    ),
                    [broken_terminal.to_string()],
                )
                .unwrap();

            let store = StateStore::open(&path, boot(case.reopen_boot))
                .unwrap_or_else(|error| panic!("{}: store failed to open: {error}", case.column));
            assert_eq!(store.recovery_report().terminals_downgraded, 1);
            assert_eq!(store.recovery_report().terminals_unreadable, 1);

            let restored = store
                .load_workspace_restored(workspace.id, None)
                .unwrap()
                .unwrap();
            assert_eq!(
                restored
                    .state
                    .cards
                    .iter()
                    .map(|card| card.id)
                    .collect::<Vec<_>>(),
                [healthy]
            );
            assert_eq!(restored.warnings.len(), 1, "{:?}", restored.warnings);
            assert_eq!(restored.warnings[0].card, broken.id);

            // The window keeps saving around the lost card, which the next
            // snapshot leaves as stored, and a further unclean reopen still
            // recovers.
            let mut lane = SaveLane {
                workspace: restored.state.generation,
                cards: restored
                    .state
                    .cards
                    .iter()
                    .map(|card| (card.id, card.generation))
                    .collect(),
            };
            lane.save(&store, &restored.state).unwrap();
            drop(store);
            let store = StateStore::open(&path, boot(case.reopen_boot)).unwrap();
            assert_eq!(store.recovery_report().terminals_unreadable, 1);
            assert_eq!(
                store
                    .load_workspace_restored(workspace.id, None)
                    .unwrap()
                    .unwrap()
                    .state
                    .cards
                    .iter()
                    .map(|card| card.id)
                    .collect::<Vec<_>>(),
                [healthy]
            );

            let inner = store.lock_inner().unwrap();
            let preserved: bool = inner
                .connection
                .query_row(
                    &format!(
                        "SELECT CAST({} AS BLOB) = CAST({} AS BLOB)
                         FROM terminal_recipes WHERE terminal_id = ?1",
                        case.column, case.value
                    ),
                    [broken_terminal.to_string()],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(
                preserved,
                "{}: the unreadable row must be left as written",
                case.value
            );
        }
    }

    #[test]
    fn wal_is_paired_with_normal_synchronous() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("state.sqlite3");
        let store = StateStore::open(&path, boot("boot-pragmas")).unwrap();
        let inner = store.lock_inner().unwrap();
        let journal_mode: String = inner
            .connection
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap();
        let synchronous: i64 = inner
            .connection
            .pragma_query_value(None, "synchronous", |row| row.get(0))
            .unwrap();
        assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
        // 1 == NORMAL. FULL would fsync on every one of the writer lane's
        // quarter-second flushes.
        assert_eq!(synchronous, 1);
    }

    #[test]
    fn unchanged_cards_are_left_alone_while_changed_cards_advance() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("state.sqlite3");
        let boot_id = boot("boot-a");
        let store = StateStore::open(&path, boot_id.clone()).unwrap();
        let mut workspace = workspace_with_terminal(&boot_id);
        let quiet_card = CardState {
            id: CardId::new(),
            generation: 0,
            title: "browser".into(),
            width_fraction: 0.4,
            existence: Existence::Open,
            kind: CardKind::Browser(BrowserSession {
                id: BrowserId::new(),
                current_url: Url::parse("https://example.com/one").unwrap(),
                history: vec![Url::parse("https://example.com/one").unwrap()],
                history_index: 0,
                scroll_x: 0.0,
                scroll_y: 0.0,
                fidelity: BrowserRestoreFidelity::HistoryAndScroll,
            }),
        };
        let quiet_id = quiet_card.id;
        let busy_id = workspace.cards[0].id;
        workspace.cards.push(quiet_card);

        let mut lane = SaveLane::default();
        assert_eq!(lane.save(&store, &workspace).unwrap().generation, 1);
        let quiet_after_first = stored_card_row(&store, quiet_id);
        let busy_after_first = stored_card_row(&store, busy_id);
        assert_eq!(quiet_after_first.0, 1);
        assert!(quiet_after_first.2.is_some());

        // A snapshot that changes nothing leaves all generations in place.
        let commit = lane.save(&store, &workspace).unwrap();
        assert_eq!(commit.generation, 1);
        assert_eq!(commit.card_generations[&quiet_id], 1);
        assert_eq!(commit.card_generations[&busy_id], 1);
        assert_eq!(stored_card_row(&store, quiet_id), quiet_after_first);
        assert_eq!(stored_card_row(&store, busy_id), busy_after_first);

        // Changing one card advances only that card.
        let mut changed = workspace.clone();
        changed.cards[0].title = "renamed".into();
        let commit = lane.save(&store, &changed).unwrap();
        assert_eq!(commit.generation, 2);
        assert_eq!(commit.card_generations[&busy_id], 2);
        assert_eq!(commit.card_generations[&quiet_id], 1);
        assert_eq!(stored_card_row(&store, quiet_id), quiet_after_first);

        changed.focused = Some(quiet_id);
        let focused = lane.save(&store, &changed).unwrap();
        assert_eq!(focused.generation, commit.generation + 1);
        assert_eq!(focused.card_generations, commit.card_generations);
        let manifest = store
            .load_workspace_manifest(workspace.id)
            .unwrap()
            .unwrap();
        assert_eq!(manifest.focused, changed.focused);
        assert_eq!(
            lane.save(&store, &changed).unwrap().generation,
            focused.generation
        );
        assert_eq!(stored_card_row(&store, busy_id).0, 2);

        // And a change confined to a side-table payload is still detected.
        let mut relaunch_ready = changed.clone();
        let CardKind::Terminal(session) = &mut relaunch_ready.cards[0].kind else {
            panic!("expected terminal card");
        };
        session.continuity = TerminalContinuity::RelaunchAvailable {
            recipe: session.launch.clone(),
            last_exit: None,
        };
        let commit = lane.save(&store, &relaunch_ready).unwrap();
        assert_eq!(commit.card_generations[&busy_id], 3);
        assert_eq!(commit.card_generations[&quiet_id], 1);

        let restored = store.load_workspace(workspace.id, None).unwrap().unwrap();
        let CardKind::Terminal(terminal) = &restored.cards[0].kind else {
            panic!("expected terminal card");
        };
        assert!(matches!(
            terminal.continuity,
            TerminalContinuity::RelaunchAvailable { .. }
        ));
        assert_eq!(restored.cards[0].title, "renamed");
        assert_eq!(restored.cards[0].generation, 3);
        assert_eq!(restored.cards[1].generation, 1);
    }

    /// How many cards `body` serialized to offer to storage, on this thread.
    fn card_writes_built(body: impl FnOnce()) -> usize {
        let before = CARD_WRITES_BUILT.with(std::cell::Cell::get);
        body();
        CARD_WRITES_BUILT.with(std::cell::Cell::get) - before
    }

    fn closed_browser(page: &str) -> CardState {
        let url = Url::parse(&format!("https://example.com/{page}")).unwrap();
        CardState {
            id: CardId::new(),
            generation: 0,
            title: page.into(),
            width_fraction: 0.5,
            existence: closed_by_user(),
            kind: CardKind::Browser(BrowserSession {
                id: BrowserId::new(),
                current_url: url.clone(),
                history: vec![url],
                history_index: 0,
                scroll_x: 0.0,
                scroll_y: 0.0,
                fidelity: BrowserRestoreFidelity::HistoryAndScroll,
            }),
        }
    }

    /// A window with one open terminal and three closed panes, saved until
    /// storage has settled every closed one.
    fn settled_closed_history(store: &StateStore, boot_id: &BootId) -> (WorkspaceState, SaveLane) {
        let mut workspace = workspace_with_terminal(boot_id);
        workspace
            .cards
            .extend(["one", "two", "three"].map(closed_browser));
        let mut lane = SaveLane::default();
        assert_eq!(
            card_writes_built(|| {
                lane.save(store, &workspace).unwrap();
            }),
            4
        );
        (workspace, lane)
    }

    #[test]
    fn unchanged_closed_cards_are_settled_once() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("state.sqlite3");
        let boot_id = boot("boot-a");
        let store = StateStore::open(&path, boot_id.clone()).unwrap();
        let (workspace, mut lane) = settled_closed_history(&store, &boot_id);
        let rows = workspace
            .cards
            .iter()
            .skip(1)
            .map(|card| stored_card_row(&store, card.id))
            .collect::<Vec<_>>();

        let changes = store.lock_inner().unwrap().connection.total_changes();
        let built = card_writes_built(|| {
            for _ in 0..3 {
                lane.save(&store, &workspace).unwrap();
            }
        });
        assert_eq!(built, 0, "#2629: no unchanged card is serialized again");
        assert_eq!(
            store.lock_inner().unwrap().connection.total_changes() - changes,
            0,
            "repeated flushes write no rows"
        );
        for (card, row) in workspace.cards.iter().skip(1).zip(&rows) {
            assert_eq!(&stored_card_row(&store, card.id), row);
            assert_eq!(lane.cards[&card.id], row.0.cast_unsigned());
        }

        // A restarted window remembers nothing, so its first flush offers
        // every card once more, and leaves each as it is.
        store.shutdown().unwrap();
        let store = StateStore::open(&path, boot_id).unwrap();
        assert_eq!(
            card_writes_built(|| {
                lane.save(&store, &workspace).unwrap();
            }),
            4
        );
        assert_eq!(
            card_writes_built(|| {
                lane.save(&store, &workspace).unwrap();
            }),
            0
        );
        for (card, row) in workspace.cards.iter().skip(1).zip(&rows) {
            assert_eq!(&stored_card_row(&store, card.id), row);
        }
    }

    /// #2629: an open card offered as storage already holds it is passed over
    /// without being serialized again, and each change to it is written, the
    /// latest last, whichever flush carries it.
    #[test]
    fn an_open_card_is_serialized_only_when_it_changes() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("state.sqlite3");
        let boot_id = boot("boot-a");
        let store = StateStore::open(&path, boot_id.clone()).unwrap();
        let (mut workspace, mut lane) = settled_closed_history(&store, &boot_id);
        let card = workspace.cards[0].id;
        let settled = stored_card_row(&store, card);
        let changes = store.lock_inner().unwrap().connection.total_changes();
        assert_eq!(
            card_writes_built(|| {
                lane.save(&store, &workspace).unwrap();
            }),
            0
        );
        assert_eq!(
            store.lock_inner().unwrap().connection.total_changes() - changes,
            0,
            "an unchanged flush writes no rows"
        );
        assert_eq!(stored_card_row(&store, card), settled);

        for (round, title) in ["first", "second", "third"].into_iter().enumerate() {
            workspace.cards[0].title = title.into();
            assert_eq!(
                card_writes_built(|| {
                    lane.save(&store, &workspace).unwrap();
                }),
                1,
                "only the changed card is serialized"
            );
            assert_eq!(
                stored_card_row(&store, card).0,
                settled.0 + 1 + round as i64
            );
        }
        // Back to a content an earlier write stored: still a change to write.
        workspace.cards[0].title = "second".into();
        assert_eq!(
            card_writes_built(|| {
                lane.save(&store, &workspace).unwrap();
            }),
            1
        );
        workspace.cards[0].title = "latest".into();
        lane.save(&store, &workspace).unwrap();
        assert_eq!(
            card_writes_built(|| {
                lane.save(&store, &workspace).unwrap();
            }),
            0
        );
        store.shutdown().unwrap();
        let store = StateStore::open(&path, boot_id).unwrap();
        let restored = store.load_card(card, None).unwrap().unwrap();
        assert_eq!(restored.title, "latest", "the latest content wins");
        assert_eq!(restored.generation, settled.0.cast_unsigned() + 5);
    }

    /// #2872: a card the window stops offering leaves what the connection
    /// remembers, even when no tombstone is written for it because storage no
    /// longer lists it under this workspace.
    #[test]
    fn a_card_the_window_stops_offering_is_forgotten() {
        let directory = tempdir().unwrap();
        let boot_id = boot("boot-a");
        let store =
            StateStore::open(directory.path().join("state.sqlite3"), boot_id.clone()).unwrap();
        let (mut workspace, mut lane) = settled_closed_history(&store, &boot_id);
        let remembered = |store: &StateStore| {
            store
                .lock_inner()
                .unwrap()
                .offered_cards
                .settled
                .keys()
                .copied()
                .collect::<BTreeSet<_>>()
        };
        assert_eq!(
            remembered(&store),
            workspace.cards.iter().map(|card| card.id).collect(),
        );
        // Tombstoned by the snapshot that drops it.
        let dropped = workspace.cards.remove(workspace.cards.len() - 1).id;
        lane.save(&store, &workspace).unwrap();
        assert!(!remembered(&store).contains(&dropped));
        // Gone from this workspace's rows without a tombstone.
        let moved = workspace.cards.remove(workspace.cards.len() - 1).id;
        store
            .lock_inner()
            .unwrap()
            .connection
            .execute_batch(&format!(
                "DELETE FROM browser_restore WHERE card_id = '{moved}';
                 DELETE FROM cards WHERE card_id = '{moved}';"
            ))
            .unwrap();
        lane.save(&store, &workspace).unwrap();
        assert_eq!(
            remembered(&store),
            workspace.cards.iter().map(|card| card.id).collect(),
        );
        store.shutdown().unwrap();
    }

    /// #2872: a refused closure the window stops offering is forgotten as
    /// well, while what the connection remembers for another workspace
    /// survives this one's saves.
    #[test]
    fn a_refused_closure_the_window_stops_offering_is_forgotten() {
        let directory = tempdir().unwrap();
        let (mut workspace, mut session) = agent_workspace(crate::agent::Provider::Claude);
        let card = workspace.cards[0].id;
        // Refused whatever storage holds, so never stored and never tombstoned.
        session.id = TerminalId::new();
        workspace.cards[0].kind = CardKind::Chat(session);
        workspace.cards[0].existence = closed_by_user();
        workspace.focused = None;
        let store = StateStore::open(directory.path().join("state.sqlite3"), boot("boot")).unwrap();
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();
        let other = workspace_with_terminal(&boot("boot"));
        let other_card = other.cards[0].id;
        SaveLane::default().save(&store, &other).unwrap();
        let remembered = |store: &StateStore| {
            let inner = store.lock_inner().unwrap();
            (
                inner.offered_cards.refused.contains_key(&card),
                inner.offered_cards.settled.contains_key(&other_card),
            )
        };
        assert_eq!(
            remembered(&store),
            (true, true),
            "each workspace keeps its own"
        );

        workspace.cards.clear();
        lane.save(&store, &workspace).unwrap();
        assert_eq!(
            remembered(&store),
            (false, true),
            "only the saved workspace forgets what it no longer offers"
        );
        store.shutdown().unwrap();
    }

    /// A settled open card whose row another path changed is written again:
    /// that path cleared the fingerprint the settlement relies on.
    #[test]
    fn a_settled_open_card_whose_fingerprint_was_cleared_is_written_again() {
        let directory = tempdir().unwrap();
        let boot_id = boot("boot-a");
        let store =
            StateStore::open(directory.path().join("state.sqlite3"), boot_id.clone()).unwrap();
        let (workspace, mut lane) = settled_closed_history(&store, &boot_id);
        let card = workspace.cards[0].id;
        let before = stored_card_row(&store, card);
        {
            let inner = store.lock_inner().unwrap();
            inner
                .connection
                .execute(
                    "UPDATE cards SET title = 'written elsewhere' WHERE card_id = ?1",
                    [card.to_string()],
                )
                .unwrap();
            inner
                .connection
                .execute(INVALIDATE_CARD_HASH, [card.to_string()])
                .unwrap();
        }
        assert_eq!(
            card_writes_built(|| {
                lane.save(&store, &workspace).unwrap();
            }),
            1
        );
        let after = stored_card_row(&store, card);
        assert_eq!(after.0, before.0 + 1);
        assert_eq!(after.2, before.2, "the snapshot's content is stored again");
        assert_eq!(
            store.load_card(card, None).unwrap().unwrap().title,
            "terminal"
        );
    }

    /// A stale base is still reported for a settled open card, which the
    /// writer rebases, rather than passed over as unchanged.
    #[test]
    fn a_settled_open_card_offered_over_a_stale_base_is_refused() {
        let directory = tempdir().unwrap();
        let boot_id = boot("boot-a");
        let store =
            StateStore::open(directory.path().join("state.sqlite3"), boot_id.clone()).unwrap();
        let (workspace, lane) = settled_closed_history(&store, &boot_id);
        let card = workspace.cards[0].id;
        let mut stale = lane.cards.clone();
        *stale.get_mut(&card).unwrap() -= 1;
        assert!(matches!(
            store.save_workspace(
                &workspace,
                SnapshotBase {
                    workspace: lane.workspace,
                    cards: &stale,
                },
            ),
            Err(StoreError::StaleGeneration { .. })
        ));
    }

    #[test]
    fn a_closed_card_changed_after_it_settled_is_written() {
        let directory = tempdir().unwrap();
        let boot_id = boot("boot-a");
        let store =
            StateStore::open(directory.path().join("state.sqlite3"), boot_id.clone()).unwrap();
        let (mut workspace, mut lane) = settled_closed_history(&store, &boot_id);
        let card = workspace.cards[2].id;
        let before = stored_card_row(&store, card);

        workspace.cards[2].title = "renamed after closing".into();
        assert_eq!(
            card_writes_built(|| {
                lane.save(&store, &workspace).unwrap();
            }),
            1
        );
        assert_eq!(stored_card_row(&store, card).0, before.0 + 1);
        assert_eq!(
            store.load_card(card, None).unwrap().unwrap().title,
            "renamed after closing"
        );
        // The new content is what is settled now.
        assert_eq!(
            card_writes_built(|| {
                lane.save(&store, &workspace).unwrap();
            }),
            0
        );
        assert_eq!(stored_card_row(&store, card).0, before.0 + 1);
    }

    /// A card's position is stored with it and fingerprinted, though it is not
    /// part of the card, so a closed card that moves is written where it now is.
    #[test]
    fn a_closed_card_that_moves_is_written_at_its_new_position() {
        let directory = tempdir().unwrap();
        let boot_id = boot("boot-a");
        let store =
            StateStore::open(directory.path().join("state.sqlite3"), boot_id.clone()).unwrap();
        let (mut workspace, mut lane) = settled_closed_history(&store, &boot_id);
        workspace.cards.swap(1, 3);
        assert_eq!(
            card_writes_built(|| {
                lane.save(&store, &workspace).unwrap();
            }),
            2
        );
        let restored = store.load_workspace(workspace.id, None).unwrap().unwrap();
        assert_eq!(
            restored
                .cards
                .iter()
                .map(|card| card.id)
                .collect::<Vec<_>>(),
            workspace
                .cards
                .iter()
                .map(|card| card.id)
                .collect::<Vec<_>>()
        );
    }

    /// A path that changes a card row outside the snapshot lane clears its
    /// fingerprint, and the next flush then writes the snapshot's content over
    /// it, as it would have before closed cards were remembered.
    #[test]
    fn a_settled_closed_card_whose_fingerprint_was_cleared_is_written_again() {
        let directory = tempdir().unwrap();
        let boot_id = boot("boot-a");
        let store =
            StateStore::open(directory.path().join("state.sqlite3"), boot_id.clone()).unwrap();
        let (workspace, mut lane) = settled_closed_history(&store, &boot_id);
        let card = workspace.cards[2].id;
        let before = stored_card_row(&store, card);
        {
            let inner = store.lock_inner().unwrap();
            inner
                .connection
                .execute(
                    "UPDATE cards SET title = 'written elsewhere' WHERE card_id = ?1",
                    [card.to_string()],
                )
                .unwrap();
            inner
                .connection
                .execute(INVALIDATE_CARD_HASH, [card.to_string()])
                .unwrap();
        }

        assert_eq!(
            card_writes_built(|| {
                lane.save(&store, &workspace).unwrap();
            }),
            1
        );
        let after = stored_card_row(&store, card);
        assert_eq!(after.0, before.0 + 1);
        assert_eq!(after.2, before.2, "the snapshot's content is stored again");
        assert_eq!(store.load_card(card, None).unwrap().unwrap().title, "two");
    }

    /// A write the store makes outside the snapshot lane, here a closed
    /// terminal's transcript metadata, leaves the next flush writing that card.
    #[test]
    fn transcript_metadata_for_a_settled_closed_terminal_is_followed_by_a_write() {
        let directory = tempdir().unwrap();
        let boot_id = boot("boot-a");
        let store =
            StateStore::open(directory.path().join("state.sqlite3"), boot_id.clone()).unwrap();
        let (mut workspace, mut lane) = settled_closed_history(&store, &boot_id);
        workspace.cards[0].existence = closed_by_user();
        workspace.focused = None;
        lane.save(&store, &workspace).unwrap();
        assert_eq!(
            card_writes_built(|| {
                lane.save(&store, &workspace).unwrap();
            }),
            0,
            "every card is closed and settled"
        );
        let card = workspace.cards[0].id;
        let CardKind::Terminal(terminal) = &workspace.cards[0].kind else {
            unreachable!("the fixture's first card is a terminal");
        };
        let before = stored_card_row(&store, card);
        store
            .save_transcript_metadata(
                terminal.id,
                &TranscriptMetadata {
                    path: terminal.transcript_path.clone().unwrap(),
                    byte_len: 123,
                    durable_offset: 100,
                    updated_at_unix_ms: 42,
                    location: None,
                },
                0,
            )
            .unwrap();
        assert_eq!(stored_card_row(&store, card).2, None);

        assert_eq!(
            card_writes_built(|| {
                lane.save(&store, &workspace).unwrap();
            }),
            1
        );
        let after = stored_card_row(&store, card);
        assert_eq!(after.0, before.0 + 1);
        assert_eq!(after.2, before.2, "the snapshot's content is stored again");
    }

    /// A closed card remembered from a flush that rolled back is written by
    /// the next flush that offers it, since storage never held it.
    #[test]
    fn a_closed_card_from_a_rolled_back_flush_is_written_again() {
        let directory = tempdir().unwrap();
        let boot_id = boot("boot-a");
        let store =
            StateStore::open(directory.path().join("state.sqlite3"), boot_id.clone()).unwrap();
        let (mut workspace, mut lane) = settled_closed_history(&store, &boot_id);
        let renamed = workspace.cards[1].id;
        let stale = workspace.cards[3].id;
        let before = stored_card_row(&store, renamed);
        let shift_generation = |delta: i64| {
            store
                .lock_inner()
                .unwrap()
                .connection
                .execute(
                    "UPDATE cards SET generation = generation + ?1 WHERE card_id = ?2",
                    params![delta, stale.to_string()],
                )
                .unwrap();
        };

        // The renamed card is written before the later card's stale base
        // rolls the whole flush back.
        workspace.cards[1].title = "renamed in a failed flush".into();
        shift_generation(1);
        assert!(matches!(
            lane.save(&store, &workspace),
            Err(StoreError::StaleGeneration { .. })
        ));
        assert_eq!(stored_card_row(&store, renamed), before);

        shift_generation(-1);
        lane.save(&store, &workspace).unwrap();
        assert_eq!(stored_card_row(&store, renamed).0, before.0 + 1);
        assert_eq!(
            store.load_card(renamed, None).unwrap().unwrap().title,
            "renamed in a failed flush"
        );
    }

    /// Remembering a settled card never hides that storage moved past the
    /// writer's base.
    #[test]
    fn a_settled_closed_card_still_reports_a_stale_base() {
        let directory = tempdir().unwrap();
        let boot_id = boot("boot-a");
        let store =
            StateStore::open(directory.path().join("state.sqlite3"), boot_id.clone()).unwrap();
        let (workspace, mut lane) = settled_closed_history(&store, &boot_id);
        let card = workspace.cards[3].id;
        store
            .lock_inner()
            .unwrap()
            .connection
            .execute(
                "UPDATE cards SET generation = generation + 1 WHERE card_id = ?1",
                [card.to_string()],
            )
            .unwrap();
        let error = lane.save(&store, &workspace).unwrap_err();
        assert!(
            matches!(&error, StoreError::StaleGeneration { entity, expected: 1, actual: 2 }
                if *entity == format!("card {card}")),
            "{error:?}"
        );
    }

    #[test]
    fn cards_added_after_the_first_commit_are_accepted() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("state.sqlite3");
        let boot_id = boot("boot-a");
        let store = StateStore::open(&path, boot_id.clone()).unwrap();
        let mut workspace = workspace_with_terminal(&boot_id);
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();

        // A card born after the workspace has a non-zero generation is new, and
        // its base generation is therefore zero — not the workspace's.
        let latecomer = CardState {
            id: CardId::new(),
            generation: 0,
            title: "repository".into(),
            width_fraction: 0.3,
            existence: Existence::Open,
            kind: CardKind::Repository(crate::model::RepositoryView {
                selected_file: None,
                project: ProjectId::new(),
                repository: PathBuf::from("/repo"),
                worktree: PathBuf::from("/repo"),
            }),
        };
        let latecomer_id = latecomer.id;
        workspace.cards.push(latecomer);
        let commit = lane.save(&store, &workspace).unwrap();
        assert_eq!(commit.card_generations[&latecomer_id], 1);

        let restored = store.load_workspace(workspace.id, None).unwrap().unwrap();
        assert_eq!(restored.cards.len(), 2);
        assert_eq!(restored.cards[1].id, latecomer_id);
    }

    #[test]
    fn an_undecodable_card_costs_only_that_card() {
        let directory = tempdir().unwrap();
        let boot_id = boot("boot-a");
        let store = StateStore::open(directory.path().join("state.sqlite3"), boot_id.clone())
            .expect("store must open");
        let mut workspace = workspace_with_terminal(&boot_id);
        let survivor = workspace.cards[0].id;
        let mut broken = workspace.cards[0].clone();
        broken.id = CardId::new();
        broken.title = "broken".into();
        let broken_terminal = TerminalId::new();
        let CardKind::Terminal(session) = &mut broken.kind else {
            unreachable!("the fixture card is a terminal")
        };
        session.id = broken_terminal;
        session.transcript_path = None;
        let broken_card = broken.id;
        workspace.cards.push(broken);
        workspace.focused = Some(broken_card);
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();

        // Exactly the corruption that used to discard the whole session: the
        // card row survives, its launch recipe does not.
        {
            let mut inner = store.lock_inner().unwrap();
            let transaction = inner.connection.transaction().unwrap();
            transaction
                .execute(
                    "DELETE FROM terminal_recipes WHERE terminal_id = ?1",
                    [broken_terminal.to_string()],
                )
                .unwrap();
            transaction.commit().unwrap();
        }

        let restored = store
            .load_workspace_restored(workspace.id, None)
            .expect("a single bad card must not fail the restore")
            .expect("the workspace still exists");
        assert_eq!(restored.state.cards.len(), 1);
        assert_eq!(restored.state.cards[0].id, survivor);
        assert_eq!(restored.warnings.len(), 1);
        assert!(
            matches!(
                &restored.warnings[0].problem,
                RestoreProblem::Unreadable(reason) if reason.contains("launch recipe")
            ) && restored.warnings[0].card == broken_card,
            "the warning must name the card and the reason: {:?}",
            restored.warnings
        );
        assert_eq!(
            restored.state.focused,
            Some(survivor),
            "focus must move off the card that could not be restored"
        );

        // And the session must still be savable afterwards; a lost card that
        // also disabled saving is the failure this replaced.
        let mut recovered = SaveLane {
            workspace: restored.state.generation,
            cards: restored
                .state
                .cards
                .iter()
                .map(|card| (card.id, card.generation))
                .collect(),
        };
        recovered
            .save(&store, &restored.state)
            .expect("a partially restored workspace must still save");
    }

    /// A card the window could not restore is not one it closed. Its row
    /// stays open and unchanged while snapshots leave it out, and a copy
    /// offered later, as a shared view's pane is, replaces the unreadable row
    /// once instead of being refused as a resurrected tombstone (#3062).
    #[test]
    fn an_unrestored_card_stays_open_until_a_later_copy_replaces_it() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("state.sqlite3");
        let boot_id = boot("boot-a");
        let mut workspace = workspace_with_terminal(&boot_id);
        let mut broken = workspace.cards[0].clone();
        broken.id = CardId::new();
        broken.title = "broken".into();
        let CardKind::Terminal(session) = &mut broken.kind else {
            unreachable!()
        };
        session.id = TerminalId::new();
        session.continuity = TerminalContinuity::RelaunchAvailable {
            recipe: session.launch.clone(),
            last_exit: None,
        };
        let broken_terminal = session.id;
        workspace.cards.push(broken.clone());
        {
            let store = StateStore::open(&path, boot_id.clone()).unwrap();
            SaveLane::default().save(&store, &workspace).unwrap();
            store.shutdown().unwrap();
        }
        // The fingerprint is left alone, as a newer build's write would leave
        // one describing content this build cannot read.
        Connection::open(&path)
            .unwrap()
            .execute(
                "UPDATE terminal_recipes SET continuity_json = '{\"state\":\"newer\"}'
                 WHERE terminal_id = ?1",
                [broken_terminal.to_string()],
            )
            .unwrap();

        let store = StateStore::open(&path, boot_id.clone()).unwrap();
        let restored = store
            .load_workspace_restored(workspace.id, None)
            .unwrap()
            .unwrap();
        assert_eq!(restored.warnings.len(), 1, "{:?}", restored.warnings);
        assert!(!restored.state.cards.iter().any(|card| card.id == broken.id));
        let stored_generation = restored.unrestored[&broken.id];
        assert_eq!(
            i64::try_from(stored_generation).unwrap(),
            stored_card_row(&store, broken.id).0,
            "the restore reports the generation the unreadable row carries"
        );
        let mut lane = SaveLane {
            workspace: restored.state.generation,
            cards: restored
                .state
                .cards
                .iter()
                .map(|card| (card.id, card.generation))
                .chain(restored.unrestored.clone())
                .collect(),
        };
        lane.save(&store, &restored.state).unwrap();
        let existence: String = store
            .lock_inner()
            .unwrap()
            .connection
            .query_row(
                "SELECT existence_json FROM cards WHERE card_id = ?1",
                [broken.id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            existence, OPEN_EXISTENCE_JSON,
            "a snapshot that never held the card must not close it"
        );

        // The shared view still holds the pane and projects it back.
        let mut projected = restored.state.clone();
        projected.cards.push(broken.clone());
        let replaced = lane
            .save(&store, &projected)
            .expect("the projected copy replaces the unreadable row");
        assert!(replaced.refused.is_empty(), "{:?}", replaced.refused);
        assert!(
            replaced.card_generations[&broken.id] > stored_generation,
            "the copy is written even though its fingerprint matches the row"
        );
        // Nothing is refused or rewritten after that.
        let settled = lane.save(&store, &projected).unwrap();
        assert!(settled.refused.is_empty(), "{:?}", settled.refused);
        assert_eq!(
            settled.card_generations[&broken.id],
            replaced.card_generations[&broken.id]
        );
        drop(store);

        let store = StateStore::open(&path, boot_id).unwrap();
        let restored = store
            .load_workspace_restored(workspace.id, None)
            .unwrap()
            .unwrap();
        assert!(restored.warnings.is_empty(), "{:?}", restored.warnings);
        let card = restored
            .state
            .cards
            .iter()
            .find(|card| card.id == broken.id)
            .expect("the replaced card restores");
        assert_eq!(card.kind, broken.kind);
    }

    #[test]
    fn a_projected_copy_repairs_only_an_unreadable_snapshot_tombstone() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("state.sqlite3");
        let boot_id = boot("boot-a");
        let store = StateStore::open(&path, boot_id.clone()).unwrap();
        let mut workspace = workspace_with_terminal(&boot_id);
        let card = workspace.cards[0].id;
        let CardKind::Terminal(terminal) = &mut workspace.cards[0].kind else {
            unreachable!()
        };
        terminal.continuity = TerminalContinuity::RelaunchAvailable {
            recipe: terminal.launch.clone(),
            last_exit: None,
        };
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();

        // Recreate the older save: an omitted card gets a tombstone, with
        // its unreadable payload left in place.
        let mut omitted = workspace.clone();
        omitted.cards.clear();
        omitted.focused = None;
        let connection = Connection::open(&path).unwrap();
        let set_continuity = |json: &str| {
            connection
                .execute("UPDATE terminal_recipes SET continuity_json = ?1", [json])
                .unwrap();
        };
        let continuity: String = connection
            .query_row("SELECT continuity_json FROM terminal_recipes", [], |row| {
                row.get(0)
            })
            .unwrap();
        set_continuity(r#"{"state":"newer"}"#);
        lane.save(&store, &omitted).unwrap();
        let tombstoned = stored_card_row(&store, card);
        let snapshot_closed: String = connection
            .query_row("SELECT existence_json FROM cards", [], |row| row.get(0))
            .unwrap();

        // A readable payload, an explicit close, and a close with operation
        // evidence must all remain closed even if the view still offers them.
        let set_tombstone = |operation_id, reason: &str| {
            let existence = Existence::Closed {
                tombstone: Tombstone {
                    operation_id,
                    closed_at_unix_ms: 1,
                    reason: Some(reason.into()),
                },
            };
            connection
                .execute(
                    "UPDATE cards SET existence_json = ?1",
                    [to_json(&existence).unwrap()],
                )
                .unwrap();
        };
        set_continuity(&continuity);
        let refusal = card_refusal(lane.save(&store, &workspace), card);
        assert!(refusal.resurrects_closed_card());
        set_continuity(r#"{"state":"newer"}"#);
        for (operation, reason) in [
            (None, "closed by user"),
            (Some(OperationId::new()), SNAPSHOT_ABSENCE_REASON),
        ] {
            set_tombstone(operation, reason);
            let refusal = card_refusal(lane.save(&store, &workspace), card);
            assert!(refusal.resurrects_closed_card());
        }
        assert_eq!(stored_card_row(&store, card), tombstoned);
        connection
            .execute("UPDATE cards SET existence_json = ?1", [snapshot_closed])
            .unwrap();

        // Simulate the first projected copy after a restart. Even eligible
        // repairs must respect a stale base, which the writer can rebase.
        drop(store);
        let store = StateStore::open(&path, boot_id).unwrap();
        let restored = store
            .load_workspace_restored(workspace.id, None)
            .unwrap()
            .unwrap();
        assert!(restored.state.cards.is_empty());
        assert!(restored.warnings.is_empty());
        let mut stale = SaveLane {
            workspace: restored.state.generation,
            cards: BTreeMap::new(),
        };
        assert!(matches!(
            stale.save(&store, &workspace),
            Err(StoreError::StaleGeneration { expected: 0, actual, .. })
                if actual == lane.cards[&card]
        ));
        assert_eq!(stored_card_row(&store, card), tombstoned);

        let repaired = lane.save(&store, &workspace).unwrap();
        assert!(repaired.refused.is_empty(), "{:?}", repaired.refused);
        assert_eq!(
            repaired.card_generations[&card],
            u64::try_from(tombstoned.0).unwrap() + 1
        );
        let settled = lane.save(&store, &workspace).unwrap();
        assert!(settled.refused.is_empty(), "{:?}", settled.refused);
        assert_eq!(settled.card_generations, repaired.card_generations);
        let restored = store
            .load_workspace_restored(workspace.id, None)
            .unwrap()
            .unwrap();
        assert!(restored.state.cards[0].existence.is_open());
        assert_eq!(restored.state.cards[0].kind, workspace.cards[0].kind);
    }

    #[test]
    fn a_close_before_repair_settles_an_unreadable_snapshot_tombstone() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("state.sqlite3");
        let store = StateStore::open(&path, boot("chat-boot")).unwrap();
        let (mut workspace, chat) = agent_workspace(crate::agent::Provider::Claude);
        let card = workspace.cards[0].id;
        let source = *chat.terminal.clone().unwrap();
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();
        workspace.cards[0].kind = CardKind::Chat(chat);
        lane.save(&store, &workspace).unwrap();
        Connection::open(&path)
            .unwrap()
            .execute("UPDATE cards SET content_json = 'unreadable'", [])
            .unwrap();
        let mut omitted = workspace.clone();
        omitted.cards.clear();
        omitted.focused = None;
        lane.save(&store, &omitted).unwrap();

        // This terminal cannot prove the original chat's handoff, but closing
        // the projected card still has to settle the user's close.
        let projected = CardKind::Terminal(TerminalSession {
            id: TerminalId::new(),
            ..source
        });
        workspace.cards[0].kind = projected;
        let mut closed = workspace.clone();
        let existence = Existence::Closed {
            tombstone: Tombstone {
                operation_id: Some(OperationId::new()),
                closed_at_unix_ms: 42,
                reason: Some("closed by user".into()),
            },
        };
        closed.cards[0].existence = existence.clone();
        closed.focused = None;
        let before = lane.cards[&card];
        let commit = lane.save(&store, &closed).unwrap();
        assert_eq!(commit.card_generations[&card], before + 1);
        let manifest = store
            .load_workspace_manifest(workspace.id)
            .unwrap()
            .unwrap();
        assert_eq!(manifest.cards[0].existence, existence);
        assert!(card_refusal(lane.save(&store, &workspace), card).resurrects_closed_card());
    }

    /// A chat card whose stored conversation does not decode holds no identity
    /// to compare a copy of the card with. The copy a shared view projects
    /// replaces it, rather than failing the whole window's save.
    #[test]
    fn a_projected_copy_replaces_an_undecodable_chat_card() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("state.sqlite3");
        let boot_id = boot("chat-boot");
        let (mut workspace, mut chat) = agent_workspace(crate::agent::Provider::Codex);
        chat.terminal = None;
        let survivor = workspace.cards[0].clone();
        let mut lost = survivor.clone();
        lost.id = CardId::new();
        lost.title = "conversation".into();
        lost.kind = CardKind::Chat(chat);
        workspace.cards.push(lost.clone());
        {
            let store = StateStore::open(&path, boot_id.clone()).unwrap();
            SaveLane::default().save(&store, &workspace).unwrap();
            store.shutdown().unwrap();
        }
        Connection::open(&path)
            .unwrap()
            .execute(
                "UPDATE cards SET content_json = '{\"from\":\"a newer build\"}'
                 WHERE card_id = ?1",
                [lost.id.to_string()],
            )
            .unwrap();

        let store = StateStore::open(&path, boot_id.clone()).unwrap();
        let restored = store
            .load_workspace_restored(workspace.id, None)
            .unwrap()
            .unwrap();
        assert_eq!(restored.warnings.len(), 1, "{:?}", restored.warnings);
        assert!(
            matches!(&restored.warnings[0].problem, RestoreProblem::Unreadable(reason) if reason.contains("chat card")),
            "{:?}",
            restored.warnings
        );
        let mut lane = SaveLane {
            workspace: restored.state.generation,
            cards: restored
                .state
                .cards
                .iter()
                .map(|card| (card.id, card.generation))
                .chain(restored.unrestored.clone())
                .collect(),
        };
        let mut projected = restored.state.clone();
        projected.cards.push(lost.clone());
        let commit = lane
            .save(&store, &projected)
            .expect("an undecodable conversation must not fail the window's save");
        assert!(commit.refused.is_empty(), "{:?}", commit.refused);
        drop(store);

        let store = StateStore::open(&path, boot_id).unwrap();
        let restored = store
            .load_workspace_restored(workspace.id, None)
            .unwrap()
            .unwrap();
        assert!(restored.warnings.is_empty(), "{:?}", restored.warnings);
        let card = restored
            .state
            .cards
            .iter()
            .find(|card| card.id == lost.id)
            .expect("the replaced conversation restores");
        assert_eq!(card.kind, lost.kind);
    }

    #[test]
    fn an_unreadable_chat_handoff_requires_the_exact_source_and_preserves_transcript_offsets() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("state.sqlite3");
        let (mut workspace, chat) = agent_workspace(crate::agent::Provider::Claude);
        let store = StateStore::open(&path, boot("chat-boot")).unwrap();
        let card = workspace.cards[0].id;
        let source = *chat.terminal.clone().unwrap();
        let mut alias = workspace_with_terminal(&boot("chat-boot")).cards[0].clone();
        let CardKind::Terminal(alias_terminal) = &alias.kind else {
            unreachable!()
        };
        let terminal_to_adopt = alias_terminal.id;
        workspace.cards.push(alias.clone());
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();
        workspace.cards[0].kind = CardKind::Chat(chat.clone());
        lane.save(&store, &workspace).unwrap();
        store
            .save_transcript_metadata(
                source.id,
                &TranscriptMetadata {
                    path: source.transcript_path.clone().unwrap(),
                    byte_len: 400,
                    durable_offset: 300,
                    updated_at_unix_ms: 1,
                    location: None,
                },
                0,
            )
            .unwrap();

        let mut unreadable = serde_json::to_value(&chat).unwrap();
        unreadable["native_continuity"] = serde_json::json!("NewerContinuity");
        let connection = Connection::open(&path).unwrap();
        let set_chat = |content: &Value| {
            connection
                .execute(
                    "UPDATE cards SET content_json = ?1 WHERE card_id = ?2",
                    params![content.to_string(), card.to_string()],
                )
                .unwrap();
        };
        set_chat(&unreadable);
        let restored = store
            .load_workspace_restored(workspace.id, None)
            .unwrap()
            .unwrap();
        assert_eq!(restored.unrestored[&card], lane.cards[&card]);

        let launch = chat.launch.terminal_recipe().unwrap();
        let terminal = TerminalSession {
            id: TerminalId::new(),
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe: launch.clone(),
                last_exit: None,
            },
            launch,
            ..source.clone()
        };
        workspace.cards[0].kind = CardKind::Terminal(terminal.clone());
        let original = stored_card_row(&store, card);
        let mut wrong_source = unreadable.clone();
        wrong_source["terminal"]["id"] = serde_json::json!(TerminalId::new());
        set_chat(&wrong_source);
        assert!(
            card_refusal(lane.save(&store, &workspace), card)
                .to_string()
                .contains("cannot replace stable terminal_id")
        );
        set_chat(&unreadable);
        let mut unrelated = terminal.clone();
        unrelated.launch.arguments.push("unrelated".into());
        workspace.cards[0].kind = CardKind::Terminal(unrelated);
        assert!(
            card_refusal(lane.save(&store, &workspace), card)
                .to_string()
                .contains("cannot replace stable terminal_id")
        );
        assert_eq!(stored_card_row(&store, card), original);
        assert!(
            store
                .load_transcript_metadata(terminal.id)
                .unwrap()
                .is_none()
        );

        let mut canonical = alias.clone();
        canonical.id = CardId::new();
        alias.existence = Existence::Closed {
            tombstone: Tombstone {
                operation_id: None,
                closed_at_unix_ms: 42,
                reason: Some("adopted by canonical pane".into()),
            },
        };
        let adoption = TerminalPaneAdoption {
            alias: alias.id,
            canonical: canonical.id,
            terminal: terminal_to_adopt,
        };
        workspace.cards[1] = alias;
        workspace.cards.push(canonical);
        let base = SnapshotBase {
            workspace: lane.workspace,
            cards: &lane.cards,
        };
        // The unrelated adoption lands around the refused pane, which keeps
        // the conversation storage holds for it.
        let commit = store.save_workspace_with_terminal_adoptions(&workspace, base, &[adoption]);
        assert!(
            card_refusal(commit, card)
                .to_string()
                .contains("cannot replace stable terminal_id")
        );
        assert_eq!(stored_card_row(&store, card), original);
        assert!(
            !store
                .load_card(adoption.alias, None)
                .unwrap()
                .unwrap()
                .existence
                .is_open()
        );
        assert!(
            store
                .load_card(adoption.canonical, None)
                .unwrap()
                .unwrap()
                .existence
                .is_open()
        );

        workspace.cards[0].kind = CardKind::Terminal(terminal.clone());
        let stored = store.stored_generations(workspace.id).unwrap();
        let base = SnapshotBase {
            workspace: stored.workspace,
            cards: &stored.cards,
        };
        let commit = store
            .save_workspace_with_terminal_adoptions(&workspace, base, &[adoption])
            .unwrap();
        assert!(commit.refused.is_empty(), "{:?}", commit.refused);
        assert!(store.load_transcript_metadata(source.id).unwrap().is_none());
        let (generation, metadata) = store
            .load_transcript_metadata(terminal.id)
            .unwrap()
            .unwrap();
        assert_eq!(generation, 1);
        assert_eq!(metadata.byte_len, 400);
        assert_eq!(metadata.durable_offset, 300);
        assert_eq!(Some(metadata.path), terminal.transcript_path);
        assert_eq!(
            store.load_card(card, None).unwrap().unwrap().kind,
            CardKind::Terminal(terminal)
        );
    }

    #[test]
    fn a_retained_handoff_recovers_unreadable_chat_evidence_after_restart() {
        for (legacy_absence, destroyed) in [(false, true), (true, true), (false, false)] {
            let directory = tempdir().unwrap();
            let path = directory.path().join("state.sqlite3");
            let boot_id = boot("chat-boot");
            let (mut workspace, chat) = agent_workspace(crate::agent::Provider::Claude);
            let card = workspace.cards[0].id;
            let source = *chat.terminal.clone().unwrap();
            let unrelated = workspace_with_terminal(&boot_id).cards[0].clone();
            let CardKind::Terminal(other) = &unrelated.kind else {
                unreachable!()
            };
            workspace.cards.push(unrelated.clone());

            let metadata = TranscriptMetadata {
                path: source.transcript_path.clone().unwrap(),
                byte_len: 400,
                durable_offset: 300,
                updated_at_unix_ms: 1,
                location: None,
            };
            {
                let store = StateStore::open(&path, boot_id.clone()).unwrap();
                let mut lane = SaveLane::default();
                lane.save(&store, &workspace).unwrap();
                workspace.cards[0].kind = CardKind::Chat(chat.clone());
                lane.save(&store, &workspace).unwrap();
                store
                    .save_transcript_metadata(source.id, &metadata, 0)
                    .unwrap();
                store.shutdown().unwrap();
            }
            let content = if destroyed {
                "destroyed".into()
            } else {
                // Restore also omits decodable rows whose native custody is invalid.
                let mut damaged = chat.clone();
                damaged.native_continuity =
                    crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
                damaged.launch.session_id = None;
                assert!(!damaged.has_valid_native_continuity());
                to_json(&damaged).unwrap()
            };
            let connection = Connection::open(&path).unwrap();
            connection
                .execute(
                    "UPDATE cards SET content_json = ?1 WHERE card_id = ?2",
                    params![content, card.to_string()],
                )
                .unwrap();
            if legacy_absence {
                let absence = Existence::Closed {
                    tombstone: Tombstone {
                        operation_id: None,
                        closed_at_unix_ms: 2,
                        reason: Some(SNAPSHOT_ABSENCE_REASON.into()),
                    },
                };
                connection
                    .execute(
                        "UPDATE cards SET existence_json = ?1 WHERE card_id = ?2",
                        params![to_json(&absence).unwrap(), card.to_string()],
                    )
                    .unwrap();
            }

            let store = StateStore::open(&path, boot_id.clone()).unwrap();
            let restored = store
                .load_workspace_restored(workspace.id, None)
                .unwrap()
                .unwrap();
            assert!(restored.unrestored.contains_key(&card));
            let base = store.stored_generations(workspace.id).unwrap();
            let snapshot_base = SnapshotBase {
                workspace: base.workspace,
                cards: &base.cards,
            };
            let recipe = chat.launch.terminal_recipe().unwrap();
            let terminal = TerminalSession {
                id: TerminalId::new(),
                launch: recipe.clone(),
                continuity: TerminalContinuity::RelaunchAvailable {
                    recipe,
                    last_exit: None,
                },
                ..source.clone()
            };
            workspace.cards[0].kind = CardKind::Terminal(terminal.clone());
            let original = stored_card_row(&store, card);
            let verify = |pane: CardId, from: TerminalId, replacement: &TerminalSession| {
                pane == card && from == source.id && replacement == &terminal
            };

            // A failed or unrelated receipt must not move the recipe or transcript.
            assert!(matches!(
                card_refusal(
                    store.save_workspace_resolving_handoffs(
                        &workspace,
                        snapshot_base,
                        &[],
                        &[],
                        |_, _, _| false,
                    ),
                    card
                ),
                StoreError::InvalidState(_)
            ));
            let base = store.stored_generations(workspace.id).unwrap();
            let snapshot_base = SnapshotBase {
                workspace: base.workspace,
                cards: &base.cards,
            };
            workspace.cards[0].kind = CardKind::Terminal(TerminalSession {
                id: other.id,
                ..terminal.clone()
            });
            assert!(matches!(
                card_refusal(
                    store.save_workspace_resolving_handoffs(
                        &workspace,
                        snapshot_base,
                        &[],
                        &[],
                        |_, _, _| true,
                    ),
                    card
                ),
                StoreError::InvalidState(_)
            ));
            assert_eq!(stored_card_row(&store, card), original);
            assert_eq!(
                store.load_transcript_metadata(source.id).unwrap(),
                Some((1, metadata.clone()))
            );
            workspace.cards[0].kind = CardKind::Terminal(terminal.clone());

            let mut canonical = unrelated.clone();
            canonical.id = CardId::new();
            workspace.cards[1].existence = Existence::Closed {
                tombstone: Tombstone {
                    operation_id: None,
                    closed_at_unix_ms: 42,
                    reason: Some("adopted by canonical pane".into()),
                },
            };
            workspace.cards.push(canonical.clone());
            let base = store.stored_generations(workspace.id).unwrap();
            let snapshot_base = SnapshotBase {
                workspace: base.workspace,
                cards: &base.cards,
            };
            let adoption = TerminalPaneAdoption {
                alias: unrelated.id,
                canonical: canonical.id,
                terminal: other.id,
            };
            // An unverified handoff keeps its pane as storage holds it while
            // the unrelated adoption lands around it.
            assert!(matches!(
                card_refusal(
                    store.save_workspace_resolving_handoffs(
                        &workspace,
                        snapshot_base,
                        &[adoption],
                        &[],
                        |_, _, _| false,
                    ),
                    card
                ),
                StoreError::InvalidState(_)
            ));
            assert_eq!(stored_card_row(&store, card), original);
            assert_eq!(
                store.load_transcript_metadata(source.id).unwrap(),
                Some((1, metadata.clone()))
            );
            assert!(
                store
                    .load_card(canonical.id, None)
                    .unwrap()
                    .unwrap()
                    .existence
                    .is_open()
            );
            let base = store.stored_generations(workspace.id).unwrap();
            let snapshot_base = SnapshotBase {
                workspace: base.workspace,
                cards: &base.cards,
            };

            // A fresh, exact daemon receipt still cannot move a different transcript.
            let set_path = |path: &Path| {
                connection
                    .execute(
                        "UPDATE transcript_metadata SET path_json = ?1 WHERE terminal_id = ?2",
                        params![to_json(&path).unwrap(), source.id.to_string()],
                    )
                    .unwrap();
            };
            set_path(Path::new("/unrelated/transcript"));
            assert!(matches!(
                card_refusal(
                    store.save_workspace_resolving_handoffs(
                        &workspace,
                        snapshot_base,
                        &[adoption],
                        &[],
                        verify,
                    ),
                    card
                ),
                StoreError::InvalidState(_)
            ));
            assert_eq!(stored_card_row(&store, card), original);
            assert!(
                store
                    .load_transcript_metadata(terminal.id)
                    .unwrap()
                    .is_none()
            );
            set_path(&metadata.path);
            let base = store.stored_generations(workspace.id).unwrap();
            let snapshot_base = SnapshotBase {
                workspace: base.workspace,
                cards: &base.cards,
            };

            let commit = store
                .save_workspace_resolving_handoffs(
                    &workspace,
                    snapshot_base,
                    &[adoption],
                    &[],
                    verify,
                )
                .unwrap();
            assert!(commit.refused.is_empty());
            store.shutdown().unwrap();

            let store = StateStore::open(&path, boot_id).unwrap();
            assert!(store.load_transcript_metadata(source.id).unwrap().is_none());
            let (generation, moved) = store
                .load_transcript_metadata(terminal.id)
                .unwrap()
                .unwrap();
            assert_eq!(generation, 1);
            assert_eq!(moved.path, metadata.path);
            assert_eq!(moved.byte_len, metadata.byte_len);
            assert_eq!(moved.durable_offset, metadata.durable_offset);
            assert_eq!(
                store.load_card(card, None).unwrap().unwrap().kind,
                CardKind::Terminal(terminal)
            );
            assert!(
                store
                    .load_card(canonical.id, None)
                    .unwrap()
                    .unwrap()
                    .existence
                    .is_open()
            );
        }
    }

    /// What a conversation offered over an unreadable terminal row is checked
    /// against stays checked: only the comparison with the stored recipe,
    /// which cannot be read, is skipped.
    #[test]
    fn a_chat_over_an_unreadable_terminal_row_must_still_resume_its_source() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("state.sqlite3");
        let boot_id = boot("chat-boot");
        let (mut workspace, mut chat) = agent_workspace(crate::agent::Provider::Codex);
        let lost = workspace.cards[0].id;
        let CardKind::Terminal(source) = &workspace.cards[0].kind else {
            unreachable!()
        };
        let terminal = source.id;
        {
            let store = StateStore::open(&path, boot_id.clone()).unwrap();
            SaveLane::default().save(&store, &workspace).unwrap();
            store.shutdown().unwrap();
        }
        Connection::open(&path)
            .unwrap()
            .execute(
                "UPDATE terminal_recipes SET recipe_json = '{\"program\":7}'
                 WHERE terminal_id = ?1",
                [terminal.to_string()],
            )
            .unwrap();

        let store = StateStore::open(&path, boot_id).unwrap();
        let restored = store
            .load_workspace_restored(workspace.id, None)
            .unwrap()
            .unwrap();
        assert_eq!(restored.warnings.len(), 1, "{:?}", restored.warnings);
        let mut lane = SaveLane {
            workspace: restored.state.generation,
            cards: restored.unrestored.clone(),
        };
        // A conversation that names no conversation to resume cannot be the
        // terminal's.
        chat.launch.session_id = None;
        workspace.generation = restored.state.generation;
        workspace.cards[0].kind = CardKind::Chat(chat);
        let refusal = card_refusal(lane.save(&store, &workspace), lost);
        assert!(
            refusal
                .to_string()
                .contains("invalid chat/terminal conversion"),
            "{refusal}"
        );
    }

    /// `agy --resume <id>` and `agy -r <id>` are `agy --conversation <id>`
    /// under the names Antigravity documents for it. A terminal running one
    /// hands its conversation to a native chat exactly as one running
    /// `--conversation` does. Read as an unknown option, the alias named no
    /// conversation, and the chat the pane switched to was one storage refuses
    /// for every snapshot that holds it.
    #[test]
    fn an_antigravity_terminal_resumed_by_an_alias_hands_its_conversation_to_chat() {
        for selector in ["--conversation", "--resume", "-r"] {
            let directory = tempdir().unwrap();
            let path = directory.path().join("state.sqlite3");
            let boot_id = boot("chat-boot");
            let mut workspace = workspace_with_terminal(&boot_id);
            let card = workspace.cards[0].id;
            let id = "8366ac47-03b0-4534-a0c6-bf94ed680926";
            let CardKind::Terminal(source) = &mut workspace.cards[0].kind else {
                unreachable!()
            };
            source.launch.program = "agy".into();
            source.launch.arguments = vec![selector.into(), id.into()];
            source.resume_hint = crate::model::agent_recovery::hint_from_launch(&source.launch);
            let source = source.clone();
            let store = StateStore::open(&path, boot_id).unwrap();
            let mut lane = SaveLane::default();
            lane.save(&store, &workspace).unwrap();

            let recipe = source
                .agent_resume_recipe()
                .unwrap_or_else(|| panic!("`agy {selector} <id>` resumes its conversation"));
            assert_eq!(recipe.arguments, ["--conversation", id], "{selector}");
            let chat = crate::chat::Session {
                native_continuity: Default::default(),
                owned_codex_listener: None,
                id: source.id,
                launch: crate::chat::Launch {
                    provider: crate::agent::Provider::Antigravity,
                    recipe,
                    session_id: Some(id.into()),
                    draft_model: None,
                },
                proof: None,
                terminal: Some(Box::new(source)),
            };
            let mut converted = workspace.clone();
            converted.cards[0].kind = CardKind::Chat(chat.clone());
            let commit = lane.save(&store, &converted).unwrap();
            assert!(commit.refused.is_empty(), "{selector}: {commit:?}");
            assert_eq!(
                store.load_card(card, None).unwrap().unwrap().kind,
                CardKind::Chat(chat),
                "{selector}"
            );
        }
    }

    /// The user closed the card already, so nothing they can see or act on is
    /// missing: a closed card that does not decode is logged, not reported,
    /// and its tombstone is left alone.
    #[test]
    fn an_undecodable_closed_card_is_not_reported() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("state.sqlite3");
        let boot_id = boot("boot-a");
        let mut workspace = workspace_with_terminal(&boot_id);
        let mut closed = workspace.cards[0].clone();
        closed.id = CardId::new();
        closed.existence = Existence::Closed {
            tombstone: Tombstone {
                operation_id: None,
                closed_at_unix_ms: 1,
                reason: None,
            },
        };
        let CardKind::Terminal(session) = &mut closed.kind else {
            unreachable!()
        };
        session.id = TerminalId::new();
        let closed_terminal = session.id;
        workspace.cards.push(closed.clone());
        {
            let store = StateStore::open(&path, boot_id.clone()).unwrap();
            SaveLane::default().save(&store, &workspace).unwrap();
            store.shutdown().unwrap();
        }
        Connection::open(&path)
            .unwrap()
            .execute(
                "UPDATE terminal_recipes SET continuity_json = '{\"state\":\"newer\"}'
                 WHERE terminal_id = ?1",
                [closed_terminal.to_string()],
            )
            .unwrap();

        let store = StateStore::open(&path, boot_id).unwrap();
        let restored = store
            .load_workspace_restored(workspace.id, None)
            .unwrap()
            .unwrap();
        assert!(restored.warnings.is_empty(), "{:?}", restored.warnings);
        assert!(restored.unrestored.is_empty(), "{:?}", restored.unrestored);
        assert!(!restored.state.cards.iter().any(|card| card.id == closed.id));
        let before = stored_card_row(&store, closed.id);
        let mut lane = SaveLane {
            workspace: restored.state.generation,
            cards: restored
                .state
                .cards
                .iter()
                .map(|card| (card.id, card.generation))
                .collect(),
        };
        lane.save(&store, &restored.state).unwrap();
        assert_eq!(stored_card_row(&store, closed.id), before);
    }

    #[test]
    fn a_clean_shutdown_leaves_no_write_ahead_log() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("state.sqlite3");
        let boot_id = boot("boot-a");
        let store = StateStore::open(&path, boot_id.clone()).unwrap();
        SaveLane::default()
            .save(&store, &workspace_with_terminal(&boot_id))
            .unwrap();
        let wal = sqlite_sidecar_path(&path, "-wal");
        assert!(
            fs::metadata(&wal).unwrap().len() > 0,
            "the commit must be in the WAL before it is checkpointed"
        );

        store.shutdown().unwrap();

        assert_eq!(
            fs::metadata(&wal)
                .map(|metadata| metadata.len())
                .unwrap_or(0),
            0,
            "a clean shutdown must fold the WAL back into the database"
        );
    }

    fn transcript_directory() -> (tempfile::TempDir, PathBuf) {
        let root = tempdir().unwrap();
        let directory = root.path().join("transcripts");
        fs::create_dir(&directory).unwrap();
        (root, directory)
    }

    fn prune_directory(
        directory: &Path,
        owners: TranscriptOwners,
        retention: TranscriptRetention,
    ) -> TranscriptPruneReport {
        TranscriptListing::scan(directory)
            .unwrap()
            .prune(&owners, retention)
    }

    fn saved_by_every_window(ids: impl IntoIterator<Item = String>) -> TranscriptOwners {
        TranscriptOwners {
            saved: ids.into_iter().collect(),
            every_window_read: true,
            ..TranscriptOwners::default()
        }
    }

    #[test]
    fn pruning_reclaims_orphans_and_oversized_files_and_never_follows_a_symlink() {
        let (root, directory) = transcript_directory();
        let live = TerminalId::new().to_string();
        let oversized = TerminalId::new().to_string();
        let orphan = TerminalId::new().to_string();
        let disguised = TerminalId::new().to_string();
        fs::write(directory.join(format!("{live}.log")), b"kept").unwrap();
        fs::write(directory.join(format!("{oversized}.log")), vec![b'x'; 4096]).unwrap();
        fs::write(directory.join(format!("{orphan}.log")), b"gone").unwrap();
        let victim = root.path().join("victim");
        fs::write(&victim, b"unchanged").unwrap();
        symlink(&victim, directory.join(format!("{disguised}.log"))).unwrap();

        let report = prune_directory(
            &directory,
            saved_by_every_window([live.clone(), oversized.clone()]),
            TranscriptRetention {
                max_file_bytes: 1024,
                max_total_bytes: 1 << 20,
            },
        );

        assert_eq!(report.removed_orphaned, 1);
        assert_eq!(report.removed_oversized, 1);
        assert_eq!(report.refused, 1);
        assert_eq!(report.retained, 1);
        assert!(directory.join(format!("{live}.log")).is_file());
        assert!(!directory.join(format!("{orphan}.log")).exists());
        assert!(!directory.join(format!("{oversized}.log")).exists());
        assert_eq!(
            fs::read(&victim).unwrap(),
            b"unchanged",
            "a symlinked entry must never be followed"
        );
        assert!(
            fs::symlink_metadata(directory.join(format!("{disguised}.log"))).is_ok(),
            "a refused entry is left exactly as it was"
        );
    }

    #[test]
    fn pruning_keeps_unclaimed_transcripts_when_ownership_is_unproven() {
        let (_root, directory) = transcript_directory();
        let unclaimed = TerminalId::new().to_string();
        fs::write(
            directory.join(format!("{unclaimed}.log")),
            b"another window's",
        )
        .unwrap();

        let report = prune_directory(
            &directory,
            TranscriptOwners::default(),
            TranscriptRetention::default(),
        );

        assert_eq!(report.removed_orphaned, 0);
        assert_eq!(report.retained, 1);
        assert!(directory.join(format!("{unclaimed}.log")).is_file());
    }

    #[test]
    fn pruning_enforces_the_directory_budget_oldest_first() {
        let (_root, directory) = transcript_directory();
        let older = TerminalId::new().to_string();
        let newer = TerminalId::new().to_string();
        for (id, age) in [(&older, 1_000_u64), (&newer, 2_000)] {
            let path = directory.join(format!("{id}.log"));
            fs::write(&path, vec![b'y'; 512]).unwrap();
            File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(UNIX_EPOCH + Duration::from_secs(age))
                .unwrap();
        }

        let report = prune_directory(
            &directory,
            saved_by_every_window([older.clone(), newer.clone()]),
            TranscriptRetention {
                max_file_bytes: 1024,
                max_total_bytes: 512,
            },
        );

        assert_eq!(report.removed_for_budget, 1);
        assert_eq!(report.retained, 1);
        assert_eq!(report.retained_bytes, 512);
        assert!(!directory.join(format!("{older}.log")).exists());
        assert!(directory.join(format!("{newer}.log")).is_file());
    }

    /// v0.2.4 parses a full TerminalSession for each archived claim.
    /// Exercise that contract against the database the replacement wrote.
    fn older_transcript_claims(database: &Path) -> TranscriptClaims {
        let connection =
            Connection::open_with_flags(database, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let mut statement = connection
            .prepare(
                "SELECT 'recipe', terminal_id, NULL FROM terminal_recipes
                 UNION ALL
                 SELECT 'metadata', terminal_id, path_json FROM transcript_metadata
                 UNION ALL
                 SELECT kind_tag, card_id, content_json FROM cards
                 WHERE kind_tag = 'chat' OR (kind_tag = 'terminal' AND content_json IS NOT NULL)",
            )
            .unwrap();
        let mut rows = statement.query([]).unwrap();
        let mut names = HashSet::new();
        while let Some(row) = rows.next().unwrap() {
            let kind: String = row.get(0).unwrap();
            let path = if kind == "terminal" {
                let content: String = row.get(2).unwrap();
                let archived: TerminalSession = serde_json::from_str(&content).unwrap();
                names.insert(archived.id.to_string());
                archived.transcript_path
            } else {
                claim_transcript_row(&mut names, &kind, row).unwrap()
            };
            if let Some(name) = path.as_deref().and_then(transcript_name) {
                names.insert(name.to_owned());
            }
        }
        TranscriptClaims {
            names,
            complete: true,
            has_legacy_prior_output: false,
        }
    }

    #[test]
    fn repeated_terminal_relaunch_keeps_saved_output_in_older_builds() {
        let (root, directory) = transcript_directory();
        let database = root.path().join("state.sqlite3");
        let boot_id = boot("boot-a");
        let store = StateStore::open(&database, boot_id.clone()).unwrap();
        let mut workspace = workspace_with_terminal(&boot_id);
        let card = &mut workspace.cards[0];
        let card_id = card.id;
        let CardKind::Terminal(original) = &mut card.kind else {
            panic!("expected terminal card");
        };
        let original_output = directory.join(format!("{}.log", original.id));
        let resumed_output = directory.join(format!("{}.log", TerminalId::new()));
        let current_output = directory.join(format!("{}.log", TerminalId::new()));
        let intermediate_id = TerminalId::new();
        let intermediate_output = directory.join(format!("{intermediate_id}.log"));
        let intermediate_alias = directory.join("inherited.log");
        let orphan = directory.join(format!("{}.log", TerminalId::new()));
        for (path, bytes) in [
            (&original_output, "before the first retry"),
            (&resumed_output, "before the second retry"),
            (&current_output, "after the second retry"),
            (&intermediate_output, "output before the first snapshot"),
            (&intermediate_alias, "inherited output"),
            (&orphan, "unclaimed output"),
        ] {
            fs::write(path, bytes).unwrap();
        }
        original.transcript_path = None;
        let mut terminal = original.clone();
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();

        for path in [&resumed_output, &current_output] {
            let mut replacement = terminal.clone();
            replacement.id = TerminalId::new();
            replacement.predecessor = Some(terminal.id);
            replacement.recovery_origin = Some(terminal.recovery_origin.unwrap_or(terminal.id));
            replacement.transcript_path = Some(path.clone());
            replacement.continuity = TerminalContinuity::RelaunchAvailable {
                recipe: replacement.launch.clone(),
                last_exit: None,
            };
            store
                .replace_terminal_identity_with_prior_output(
                    card_id,
                    terminal.id,
                    &replacement,
                    &[PriorTerminalTranscript {
                        terminal_id: intermediate_id,
                        path: Some(intermediate_alias.clone()),
                    }],
                )
                .unwrap();
            terminal = replacement;
        }
        let saved = store.load_workspace(workspace.id, None).unwrap().unwrap();
        assert_eq!(saved.cards.len(), 1);
        assert_eq!(store.list_workspaces().unwrap().len(), 1);
        let archived_count: u32 = store
            .lock_inner()
            .unwrap()
            .connection
            .query_row(
                "SELECT count(*) FROM cards WHERE workspace_id = ?1
                   AND json_extract(content_json, '$.origin_card_id') = ?2",
                params![TRANSCRIPT_ARCHIVE_WORKSPACE, card_id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(archived_count, 3);
        lane.save(&store, &saved).unwrap();
        store.shutdown().unwrap();
        drop(store);

        assert_eq!(
            read_navigable_session_ids(&database).unwrap(),
            [terminal.id]
        );
        assert_eq!(read_open_migration_sessions(&database).unwrap().len(), 1);
        let claims = older_transcript_claims(&database);
        assert_eq!(read_claimed_transcript_names(&database).unwrap(), claims);
        let mut owners = saved_by_every_window([]);
        owners.add_window(claims);
        let report = prune_directory(&directory, owners, TranscriptRetention::default());
        assert_eq!(report.removed_orphaned, 1);
        assert!(!orphan.exists());
        assert_eq!(
            fs::read_to_string(original_output).unwrap(),
            "before the first retry"
        );
        assert_eq!(
            fs::read_to_string(resumed_output).unwrap(),
            "before the second retry"
        );
        assert_eq!(
            fs::read_to_string(current_output).unwrap(),
            "after the second retry"
        );
        assert_eq!(
            fs::read_to_string(intermediate_output).unwrap(),
            "output before the first snapshot"
        );
        assert_eq!(
            fs::read_to_string(intermediate_alias).unwrap(),
            "inherited output"
        );
    }

    #[test]
    fn prior_terminal_output_backfill_covers_unopened_windows_and_respects_retention() {
        for peer_window in [false, true] {
            let (root, directory) = transcript_directory();
            let database = root.path().join("state.sqlite3");
            let boot_id = boot("boot-a");
            let terminal_id = TerminalId::new();
            let default = directory.join(format!("{terminal_id}.log"));
            let budget = directory.join("budget.log");
            let oversized = directory.join("oversized.log");
            fs::write(&default, b"saved").unwrap();
            fs::write(&budget, b"older").unwrap();
            fs::write(&oversized, b"over the cap").unwrap();
            File::options()
                .write(true)
                .open(&budget)
                .unwrap()
                .set_modified(UNIX_EPOCH)
                .unwrap();
            let key = format!(
                "{PRIOR_TERMINAL_OUTPUT_PREFIX}{}:{terminal_id}",
                CardId::new()
            );
            {
                let store = StateStore::open(&database, boot_id.clone()).unwrap();
                let mut inner = store.lock_inner().unwrap();
                let transaction = inner.connection.transaction().unwrap();
                let prior = serde_json::json!({
                    "terminal_id": terminal_id,
                    "paths": [&budget, &oversized],
                });
                set_metadata(&transaction, &key, &prior.to_string()).unwrap();
                transaction.commit().unwrap();
            }
            assert!(older_transcript_claims(&database).names.is_empty());
            let before = read_claimed_transcript_names(&database).unwrap();
            assert!(before.complete && before.has_legacy_prior_output);
            if peer_window {
                assert_eq!(
                    read_claimed_transcript_names_for_pruning(&database).unwrap(),
                    before,
                );
            } else {
                let reopened = StateStore::open(&database, boot_id).unwrap();
                assert!(reopened.list_workspaces().unwrap().is_empty());
            }

            let claims = older_transcript_claims(&database);
            assert_eq!(claims.names, before.names);
            assert_eq!(claims, read_claimed_transcript_names(&database).unwrap());
            let mut owners = saved_by_every_window([]);
            owners.add_window(claims);
            let report = prune_directory(
                &directory,
                owners,
                TranscriptRetention {
                    max_total_bytes: 5,
                    max_file_bytes: 5,
                },
            );
            assert_eq!(report.removed_orphaned, 0);
            assert_eq!(report.removed_oversized, 1);
            assert_eq!(report.removed_for_budget, 1);
            assert!(!budget.exists());
            assert!(!oversized.exists());
            assert_eq!(fs::read(&default).unwrap(), b"saved");
        }
    }

    #[test]
    fn compact_terminal_claims_are_repaired_in_owned_and_peer_stores() {
        for peer_window in [false, true] {
            let (root, directory) = transcript_directory();
            let database = root.path().join("state.sqlite3");
            let boot_id = boot("boot-a");
            let terminal_id = TerminalId::new();
            let path = directory.join("prior-output.log");
            let corrupt_card = CardId::new().to_string();
            let corrupt_payload = r#"{"id":"not-a-terminal-id","transcript_path":null}"#;
            {
                let store = StateStore::open(&database, boot_id.clone()).unwrap();
                let mut inner = store.lock_inner().unwrap();
                let transaction = inner.connection.transaction().unwrap();
                save_prior_terminal_output(&transaction, None, terminal_id, Some(&path)).unwrap();
                transaction
                    .execute(
                        "UPDATE cards SET card_id = CAST(x'ff' AS TEXT),
                            content_json = json_remove(content_json, '$.launch', '$.continuity')
                         WHERE workspace_id = ?1",
                        [TRANSCRIPT_ARCHIVE_WORKSPACE],
                    )
                    .unwrap();
                transaction
                    .execute(
                        "INSERT INTO cards
                            (card_id, workspace_id, ordinal, generation, title, width_fraction,
                             existence_json, kind_tag, content_json, updated_at_unix_ms)
                         SELECT ?2, workspace_id, 1, generation, title, width_fraction,
                                existence_json, kind_tag, ?3, updated_at_unix_ms
                         FROM cards WHERE workspace_id = ?1",
                        params![TRANSCRIPT_ARCHIVE_WORKSPACE, corrupt_card, corrupt_payload],
                    )
                    .unwrap();
                transaction.commit().unwrap();
            }

            let compact = read_claimed_transcript_names(&database).unwrap();
            assert!(!compact.complete && compact.has_legacy_prior_output);
            if peer_window {
                assert_eq!(
                    read_claimed_transcript_names_for_pruning(&database).unwrap(),
                    compact,
                );
            } else {
                StateStore::open(&database, boot_id).unwrap();
            }
            let repaired = read_claimed_transcript_names(&database).unwrap();
            assert_eq!(repaired.names, compact.names);
            assert!(!repaired.complete && !repaired.has_legacy_prior_output);
            let connection = Connection::open(&database).unwrap();
            let saved_corrupt: String = connection
                .query_row(
                    "SELECT content_json FROM cards WHERE card_id = ?1",
                    [&corrupt_card],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(saved_corrupt, corrupt_payload);
            connection
                .execute("DELETE FROM cards WHERE card_id = ?1", [&corrupt_card])
                .unwrap();
            assert_eq!(older_transcript_claims(&database).names, repaired.names);
        }
    }

    #[test]
    fn a_stored_terminal_keeps_its_transcript() {
        let (_root, directory) = transcript_directory();
        let store_directory = tempdir().unwrap();
        let boot_id = boot("boot-a");
        let store = StateStore::open(
            store_directory.path().join("state.sqlite3"),
            boot_id.clone(),
        )
        .unwrap();
        let workspace = workspace_with_terminal(&boot_id);
        let CardKind::Terminal(session) = &workspace.cards[0].kind else {
            unreachable!("the fixture card is a terminal")
        };
        let live = session.id.to_string();
        SaveLane::default().save(&store, &workspace).unwrap();
        let orphan = TerminalId::new().to_string();
        fs::write(directory.join(format!("{live}.log")), b"live").unwrap();
        fs::write(directory.join(format!("{orphan}.log")), b"orphan").unwrap();

        let report = store
            .prune_transcripts(
                TranscriptListing::scan(&directory).unwrap(),
                saved_by_every_window([]),
                TranscriptRetention::default(),
            )
            .unwrap();

        assert_eq!(report.removed_orphaned, 1);
        assert_eq!(report.retained, 1);
        assert!(directory.join(format!("{live}.log")).is_file());
        assert!(!directory.join(format!("{orphan}.log")).exists());
    }

    /// A terminal returned from a conversation keeps appending to the
    /// transcript of the terminal the conversation started from, and the
    /// conversation carries that path meanwhile. Both claim the file by name.
    #[test]
    fn stored_terminals_and_conversations_claim_the_transcripts_they_inherited() {
        let store_directory = tempdir().unwrap();
        let store = StateStore::open(
            store_directory.path().join("state.sqlite3"),
            boot("chat-boot"),
        )
        .unwrap();
        let (mut workspace, mut conversation) = agent_workspace(crate::agent::Provider::Claude);
        let returned_from = TerminalId::new();
        let CardKind::Terminal(terminal) = &mut workspace.cards[0].kind else {
            unreachable!("the fixture card is a terminal")
        };
        terminal.transcript_path = Some(PathBuf::from(format!("/transcripts/{returned_from}.log")));
        let carried = TerminalId::new();
        conversation.id = TerminalId::new();
        let source = conversation.terminal.as_mut().unwrap();
        source.id = conversation.id;
        source.transcript_path = Some(PathBuf::from(format!("/transcripts/{carried}.log")));
        conversation.launch.recipe = source.launch.clone();
        let mut chat_card = workspace.cards[0].clone();
        chat_card.id = CardId::new();
        chat_card.kind = CardKind::Chat(conversation);
        workspace.cards.push(chat_card);
        SaveLane::default().save(&store, &workspace).unwrap();

        let claimed = store.claimed_transcript_names().unwrap();

        assert!(claimed.complete);
        assert!(claimed.names.contains(&returned_from.to_string()));
        assert!(claimed.names.contains(&carried.to_string()));
        assert_eq!(
            read_claimed_transcript_names(&store_directory.path().join("state.sqlite3")).unwrap(),
            claimed,
            "another window reads the same claims"
        );

        // A chat row missing its payload cannot establish orphanhood, even
        // when the remaining rows can account for all of their own files.
        store
            .lock_inner()
            .unwrap()
            .connection
            .execute(
                "UPDATE cards SET kind_tag = 'chat', content_json = NULL WHERE card_id = ?1",
                [workspace.cards[0].id.to_string()],
            )
            .unwrap();

        let incomplete = store.claimed_transcript_names().unwrap();
        assert!(!incomplete.complete);
        assert_eq!(incomplete.names, claimed.names);
        assert_eq!(
            read_claimed_transcript_names(&store.path).unwrap(),
            incomplete,
        );
    }

    /// #3388: a window starts a terminal, whose writer creates its transcript,
    /// and another window prunes before the first has saved the terminal. The
    /// daemon holds it, so its writer keeps appending to the same file.
    #[test]
    fn a_transcript_the_daemon_holds_survives_every_rule_before_any_window_saves_it() {
        use std::io::Write as _;
        let (_root, directory) = transcript_directory();
        let store_directory = tempdir().unwrap();
        let store =
            StateStore::open(store_directory.path().join("state.sqlite3"), boot("boot-a")).unwrap();
        let running = TerminalId::new().to_string();
        let path = directory.join(format!("{running}.log"));
        let mut writer = File::create(&path).unwrap();
        writer.write_all(&[b'x'; 2048]).unwrap();

        let report = store
            .prune_transcripts(
                TranscriptListing::scan(&directory).unwrap(),
                TranscriptOwners {
                    resident: HashSet::from([running]),
                    every_window_read: true,
                    ..TranscriptOwners::default()
                },
                TranscriptRetention {
                    max_file_bytes: 1024,
                    max_total_bytes: 1024,
                },
            )
            .unwrap();
        writer.write_all(b" and after").unwrap();

        assert_eq!(report.removed(), 0);
        assert_eq!(report.retained, 1);
        assert!(fs::read(&path).unwrap().ends_with(b"x and after"));
    }

    #[test]
    fn a_transcript_created_after_the_listing_is_not_judged() {
        let (_root, directory) = transcript_directory();
        let listing = TranscriptListing::scan(&directory).unwrap();
        let started = directory.join(format!("{}.log", TerminalId::new()));
        fs::write(&started, b"first output").unwrap();

        let report = listing.prune(&saved_by_every_window([]), TranscriptRetention::default());

        assert_eq!(report, TranscriptPruneReport::default());
        assert!(started.is_file());
    }

    #[test]
    fn pruning_budgets_only_nonresident_transcripts_but_reports_all_retained_bytes() {
        let (_root, directory) = transcript_directory();
        let resident = directory.join("resident.log");
        let older = directory.join("older.log");
        let newer = directory.join("newer.log");
        fs::write(&resident, vec![b'r'; 2048]).unwrap();
        for (path, age) in [(&older, 1_000), (&newer, 2_000)] {
            fs::write(path, vec![b's'; 512]).unwrap();
            File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(UNIX_EPOCH + Duration::from_secs(age))
                .unwrap();
        }

        let report = prune_directory(
            &directory,
            TranscriptOwners {
                resident: HashSet::from(["resident".into()]),
                ..saved_by_every_window(["older".into(), "newer".into()])
            },
            TranscriptRetention {
                max_file_bytes: 1024,
                max_total_bytes: 512,
            },
        );

        assert_eq!(report.removed_oversized, 0);
        assert_eq!(report.removed_for_budget, 1);
        assert_eq!(report.retained, 2);
        assert_eq!(report.retained_bytes, 2560);
        assert!(resident.is_file());
        assert!(!older.exists());
        assert!(newer.is_file());
    }

    #[test]
    fn retained_live_reset_keeps_same_host_snapshot_contract_and_rejects_downgrade() {
        let directory = tempdir().unwrap();
        let store =
            StateStore::open(directory.path().join("reset.sqlite3"), boot("chat-boot")).unwrap();
        let (mut workspace, mut source) = agent_workspace(crate::agent::Provider::Claude);
        source.proof = source.terminal.as_ref().unwrap().continuity.live_proof();
        source.terminal = None;
        source.native_continuity =
            crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
        let card = workspace.cards[0].id;
        workspace.cards[0].kind = CardKind::Chat(source.clone());
        let mut lane = SaveLane::default();
        lane.save(&store, &workspace).unwrap();
        let mut reset = source.clone();
        reset.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        workspace.cards[0].kind = CardKind::Chat(reset.clone());
        lane.save(&store, &workspace).unwrap();
        let mut downgraded = reset.clone();
        downgraded.native_continuity = crate::chat::NativeContinuity::ReconnectOnly;
        workspace.cards[0].kind = CardKind::Chat(downgraded);
        assert!(matches!(
            card_refusal(lane.save(&store, &workspace), workspace.cards[0].id),
            StoreError::InvalidState(_)
        ));
        let mut unproved = source.clone();
        unproved.proof.as_mut().unwrap().host_incarnation = "another-daemon".into();
        assert!(store.rebind_chat_upgrade(card, &reset, &unproved).is_err());
        assert_eq!(
            store.load_card(card, None).unwrap().unwrap().kind,
            CardKind::Chat(reset)
        );
    }
}
