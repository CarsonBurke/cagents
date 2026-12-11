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
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use thiserror::Error;

use crate::{
    model::{
        BootId, BrowserRestoreFidelity, BrowserSession, CardId, CardKind, CardState, Cards,
        ChannelId, Existence, HostSessionProof, KeptChatDraft, OperationId, ProjectChannel,
        ProjectId, ProjectState, SavedQueue, TerminalContinuity, TerminalId, TerminalSession,
        Tombstone, TranscriptMetadata, WorkspaceDestination, WorkspaceId, WorkspaceState,
        WorktreeId, WorktreeState, normalize_project_channels,
    },
    secure_file::{
        migrate_existing_private_file, prepare_private_directory, validate_and_privatize_open_file,
    },
    terminal::{DEFAULT_TRANSCRIPT_MAX_BYTES, TRANSCRIPT_TRUNCATED_MARKER},
};

pub use crate::project_sessions::SavedSessionOwner;
pub use crate::repository::{PendingOperation, PendingOperationStatus};
pub use project_owners::{add_saved_owners, read_project_session_owners};
#[cfg(feature = "ui")]
pub use pull_request_memory::{PullRequestMemoryStore, RememberedList};
use refusal::invalid_state;
pub use refusal::{CARD_RESURRECTION, RefusedCheck, Violation};
use schema::migrate;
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
    /// How many other devices' layouts were left out: unreadable by this
    /// build, or at odds with the rest of the workspace. Only where those
    /// devices' panes were shown is lost; the devices still hold them.
    pub unread_device_layouts: usize,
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
    pub recovered_chat_prompts: Vec<crate::model::RecoveredChatPrompts>,
    pub kept_chat_drafts: HashMap<CardId, crate::model::KeptChatDraft>,
    pub stopping_chats: Vec<crate::model::StoppingChat>,
    pub device_layouts: BTreeMap<crate::device::DeviceId, crate::model::DeviceLayout>,
    /// How many devices' stored layouts this build could not read. Storage
    /// keeps them; see [`save_device_layouts`].
    pub unread_device_layouts: usize,
    pub pending_chat_close_acknowledgements: BTreeSet<uuid::Uuid>,
    pub closed_card_devices: BTreeMap<CardId, crate::device::DeviceId>,
    pub pending_chat_pane_removals: HashMap<CardId, crate::chat::Session>,
    pub pending_pane_closes: HashMap<CardId, crate::workspace_model::views::PendingPaneClose>,
    pub releasing_terminals: Vec<crate::model::ReleasingTerminal>,
    pub deferred_pane_removals:
        std::collections::HashMap<crate::model::CardId, crate::model::DeferredPaneRemoval>,
    pub agent_updates: BTreeMap<CardId, Option<(ProjectId, WorktreeId)>>,
    pub workspace_history: Vec<WorkspaceDestination>,
    pub repository_navigation: HashMap<CardId, crate::model::RepositoryNavigation>,
    pub workspace_model_identity: Option<uuid::Uuid>,
    pub local_only_cards: HashSet<CardId>,
    pub history_chat_readers: HashMap<CardId, crate::model::SavedHistoryChat>,
    pub pending_chat_admissions: HashMap<CardId, crate::chat::Session>,
    pub pending_terminal_creations: HashSet<CardId>,
    pub cards: Vec<CardSummary>,
    pub updated_at_unix_ms: i64,
}

/// Older windows can still read the waiting-message row. They see an
/// already-submitted steer as a read-only next-step preview, which their
/// recovery path does not send again. Current windows recover its exact state.
#[derive(Deserialize, Serialize)]
struct StoredWaitingQueue {
    #[serde(flatten)]
    queue: SavedQueue,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    with_agent: Vec<(usize, bool)>,
}

impl StoredWaitingQueue {
    fn for_save(mut queue: SavedQueue) -> Self {
        let with_agent = encode_submitted_queue(&mut queue.messages);
        Self { queue, with_agent }
    }

    fn restore(mut self) -> SavedQueue {
        decode_submitted_queue(&mut self.queue.messages, self.with_agent);
        self.queue
    }
}

/// Closing a chat uses the same compatible encoding for its archived queue.
#[derive(Deserialize, Serialize)]
struct StoredKeptChatDraft {
    #[serde(flatten)]
    draft: KeptChatDraft,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    with_agent: Vec<(usize, bool)>,
}

impl StoredKeptChatDraft {
    fn for_save(mut draft: KeptChatDraft) -> Self {
        let with_agent = encode_submitted_queue(&mut draft.waiting);
        Self { draft, with_agent }
    }

    fn restore(mut self) -> KeptChatDraft {
        decode_submitted_queue(&mut self.draft.waiting, self.with_agent);
        self.draft
    }
}

fn encode_submitted_queue(messages: &mut [crate::chat::QueuedMessage]) -> Vec<(usize, bool)> {
    use crate::chat::QueueDelivery;

    let mut with_agent = Vec::new();
    for (index, message) in messages.iter_mut().enumerate() {
        if message.delivery == QueueDelivery::WithAgent {
            with_agent.push((index, message.editable));
            message.delivery = QueueDelivery::NextStep;
            message.editable = false;
        }
    }
    with_agent
}

fn decode_submitted_queue(
    messages: &mut [crate::chat::QueuedMessage],
    with_agent: Vec<(usize, bool)>,
) {
    use crate::chat::QueueDelivery;

    for (index, editable) in with_agent {
        if let Some(message) = messages.get_mut(index)
            && message.delivery == QueueDelivery::NextStep
            && !message.editable
        {
            message.delivery = QueueDelivery::WithAgent;
            message.editable = editable;
        }
    }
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

fn pending_status_name(status: PendingOperationStatus) -> &'static str {
    match status {
        PendingOperationStatus::Pending => "pending",
        PendingOperationStatus::NeedsReconciliation => "needs_reconciliation",
        PendingOperationStatus::Applied => "applied",
        PendingOperationStatus::RolledBack => "rolled_back",
    }
}

fn parse_pending_status(value: &str) -> Result<PendingOperationStatus> {
    match value {
        "pending" => Ok(PendingOperationStatus::Pending),
        "needs_reconciliation" => Ok(PendingOperationStatus::NeedsReconciliation),
        "applied" => Ok(PendingOperationStatus::Applied),
        "rolled_back" => Ok(PendingOperationStatus::RolledBack),
        other => Err(StoreError::corrupt_row(
            "pending-operation status",
            format!("unknown status `{other}`"),
        )),
    }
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

/// A daemon-authorized canonical terminal whose retired owner is resolved by
/// the persistence writer. Its old pane can close in the same checkpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalPaneRestoration {
    pub canonical: CardId,
    pub terminal: TerminalId,
    /// Old panes whose shared removals still showed this terminal. More than
    /// one pane may have retired before the writer resolves the stored owner.
    pub retired_terminal_panes: BTreeSet<CardId>,
}

fn select_terminal_adoption(
    connection: &Connection,
    state: &WorkspaceState,
    canonical: CardId,
    terminal: TerminalId,
    closes_with_snapshot: bool,
) -> Result<Option<TerminalPaneAdoption>> {
    let owner: Option<(String, String, String)> = connection
        .query_row(
            "SELECT c.card_id,c.workspace_id,c.existence_json FROM terminal_recipes t
             JOIN cards c ON c.card_id=t.card_id WHERE t.terminal_id=?1 AND c.kind_tag='terminal'",
            [terminal.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((owner, workspace, existence)) = owner else {
        return Ok(None);
    };
    let alias = parse_id("terminal owner", &owner)?;
    if alias == canonical || workspace != state.id.to_string() {
        return Ok(None);
    }
    let Some(source) = state.cards.iter().find(|card| card.id == alias) else {
        return Ok(None);
    };
    let stored = from_json::<Existence>("terminal owner existence", &existence)?;
    // A canonical shared pane can be presented in the same snapshot that
    // records its predecessor's close. The adoption transaction checks the
    // old card's generation and moves its recipe with that tombstone.
    let matching_closure = source.existence == stored
        || (closes_with_snapshot && stored.is_open() && is_explicit_close(&source.existence));
    if !matches!(source.existence, Existence::Closed { .. })
        || !matching_closure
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

fn select_paired_terminal_return(
    transaction: &Transaction<'_>,
    state: &WorkspaceState,
    restoration: &TerminalPaneRestoration,
) -> Result<Option<TerminalPaneAdoption>> {
    if restoration.retired_terminal_panes.is_empty() {
        return Ok(None);
    }
    let row = transaction
        .query_row(
            "SELECT c.card_id,c.existence_json,c.content_json FROM cards c JOIN terminal_recipes r USING(card_id)
             WHERE c.workspace_id=?1 AND c.kind_tag='chat' AND r.terminal_id=?2",
            params![state.id.to_string(), restoration.terminal.to_string()],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, nullable_chat_content(row, 2)?)),
        )
        .optional()?;
    let Some((alias, existence, content)) = row else {
        return Ok(None);
    };
    let alias = parse_id("paired chat owner", &alias)?;
    if !restoration.retired_terminal_panes.contains(&alias) {
        return Ok(None);
    }
    let Some(returned) = state.cards.iter().find_map(|card| match &card.kind {
        CardKind::Terminal(terminal)
            if card.id == alias
                && is_explicit_close(&card.existence)
                && terminal.id == restoration.terminal =>
        {
            Some(terminal)
        }
        _ => None,
    }) else {
        return Ok(None);
    };
    let original = from_json_bytes::<crate::chat::Session>("paired chat", &content)?;
    let archived = load_terminal_record(transaction, alias)?;
    let canonical = state.cards.iter().find_map(|card| match &card.kind {
        CardKind::Terminal(terminal) if card.id == restoration.canonical => Some(terminal),
        _ => None,
    });
    if !from_json::<Existence>("paired chat existence", &existence)?.is_open()
        || original.launch.provider != crate::agent::Provider::Codex
        || original.id != returned.id
        || !original.has_valid_native_continuity()
        || !original
            .proof
            .as_ref()
            .is_some_and(crate::model::HostSessionProof::is_complete)
        || returned.continuity.live_proof() != original.proof
        || !original
            .terminal
            .as_deref()
            .is_some_and(|paired| same_returned_terminal(paired, returned))
        || !same_returned_terminal(&archived, returned)
        || !canonical.is_some_and(|terminal| same_returned_terminal(terminal, returned))
    {
        return Err(invalid_state!(
            "paired terminal restoration does not match its saved chat"
        ));
    }
    Ok(Some(TerminalPaneAdoption {
        alias,
        canonical: restoration.canonical,
        terminal: returned.id,
    }))
}

fn same_returned_terminal(left: &TerminalSession, right: &TerminalSession) -> bool {
    left.id == right.id
        && left.launch == right.launch
        && left.transcript_path == right.transcript_path
        && left.owned_codex_listener == right.owned_codex_listener
        && left.recovery_origin == right.recovery_origin
        && left.predecessor == right.predecessor
        && left.continuity.live_proof() == right.continuity.live_proof()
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
    if select_terminal_adoption(
        transaction,
        state,
        recovery.canonical,
        recovery.terminal,
        false,
    )? != Some(recovery)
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
        select_terminal_adoption(&inner.connection, state, canonical, terminal, false)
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
        let mut paired_returns = Vec::new();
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
            let ordinary = select_terminal_adoption(
                &transaction,
                state,
                restoration.canonical,
                restoration.terminal,
                true,
            )?;
            let adoption = if ordinary.is_some() {
                ordinary
            } else {
                let paired = select_paired_terminal_return(&transaction, state, restoration)?;
                paired_returns.extend(paired);
                paired
            };
            if let Some(adoption) = adoption
                && !adoptions.contains(&adoption)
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
            let row: Option<(String, u64, String)> = transaction
                .query_row(
                    "SELECT workspace_id,generation,kind_tag FROM cards WHERE card_id=?1",
                    [adoption.alias.to_string()],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;
            let Some((workspace, generation, kind)) = row else {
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
            if kind != PersistedCardKind::Terminal.as_str()
                && !(kind == PersistedCardKind::Chat.as_str() && paired_returns.contains(adoption))
            {
                return Err(invalid_state!(
                    "pane adoption requires the saved alias to hold a terminal"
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
            transaction.execute(
                "UPDATE cards SET kind_tag='terminal',content_json=?1,content_hash=NULL,
                   existence_json=?2,generation=?3,updated_at_unix_ms=?4 WHERE card_id=?5",
                params![
                    to_json(&archived)?,
                    to_json(&source.existence)?,
                    u64_to_i64(next, "card generation")?,
                    now_unix_ms(),
                    adoption.alias.to_string(),
                ],
            )?;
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
        let Some(mut manifest) = load_workspace_manifest_connection(&transaction, id)? else {
            return Ok(None);
        };
        let unread_device_layouts =
            manifest.unread_device_layouts + admit_device_layouts(&mut manifest);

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
            recovered_chat_prompts: manifest.recovered_chat_prompts,
            kept_chat_drafts: manifest.kept_chat_drafts,
            returned_chat_queues,
            stopping_chats: manifest.stopping_chats,
            device_layouts: manifest.device_layouts,
            pending_chat_close_acknowledgements: manifest.pending_chat_close_acknowledgements,
            closed_card_devices: manifest.closed_card_devices,
            pending_chat_pane_removals: manifest.pending_chat_pane_removals,
            pending_pane_closes: manifest.pending_pane_closes,
            releasing_terminals: manifest.releasing_terminals,
            deferred_pane_removals: manifest.deferred_pane_removals,
            agent_updates: manifest.agent_updates,
            workspace_history: manifest.workspace_history,
            repository_navigation: manifest.repository_navigation,
            workspace_model_identity: manifest.workspace_model_identity,
            local_only_cards: manifest.local_only_cards,
            history_chat_readers: manifest.history_chat_readers,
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
            unread_device_layouts,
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
                pending_status_name(operation.status),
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
            params![
                pending_status_name(resolution),
                now_unix_ms(),
                id.to_string()
            ],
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
                pending_status_name(status),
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
                status: parse_pending_status(&status)?,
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

impl From<crate::repository::WorktreeJournalViolation> for StoreError {
    fn from(violation: crate::repository::WorktreeJournalViolation) -> Self {
        Self::InvalidState(Violation::new(violation.check, violation.message))
    }
}

impl crate::repository::WorktreeOperationStore for StateStore {
    type Error = StoreError;

    fn begin_operation(&self, operation: &PendingOperation) -> Result<()> {
        self.begin_operation(operation)
    }

    fn begin_operation_replacing_worktree_creations(
        &self,
        operation: &PendingOperation,
        creations: &[PendingOperation],
    ) -> Result<()> {
        self.begin_operation_replacing_worktree_creations(operation, creations)
    }

    fn update_operation(
        &self,
        id: OperationId,
        expected: &Value,
        payload: &Value,
        status: PendingOperationStatus,
    ) -> Result<()> {
        self.update_operation(id, expected, payload, status)
    }

    fn release_worktree_creation(&self, id: OperationId) -> Result<()> {
        self.release_worktree_creation(id)
    }

    fn journaled_worktree_operations(&self) -> Result<Vec<PendingOperation>> {
        self.journaled_worktree_operations()
    }

    fn journaled_worktree_operation(&self, id: OperationId) -> Result<Option<PendingOperation>> {
        self.journaled_worktree_operation(id)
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
            (!queue.is_empty()).then(|| (*id, StoredWaitingQueue::for_save(queue)))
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
    set_metadata(
        transaction,
        &format!("workspace:{workspace_id}:navigation:recovered_chat_prompts"),
        &to_json(&state.recovered_chat_prompts)?,
    )?;
    let mut kept_drafts = state
        .kept_chat_drafts
        .iter()
        .filter(|(id, draft)| !open_chats.contains_key(id) || draft.keeps_queue_at_origin())
        .map(|(id, draft)| (*id, draft.clone()))
        .collect::<HashMap<_, _>>();
    crate::model::KeptChatDraft::retain_recent(&mut kept_drafts, timestamp);
    let kept_drafts: HashMap<_, _> = kept_drafts
        .into_iter()
        .map(|(card, draft)| (card, StoredKeptChatDraft::for_save(draft)))
        .collect();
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
    // Under a key of its own, outside the navigation fields, so nothing that
    // reads or copies those, and no older build, sees another device's
    // channels. A window that shows one device writes nothing.
    save_device_layouts(transaction, &device_layouts_key(&workspace_id), state)?;
    set_metadata(
        transaction,
        &format!("workspace:{workspace_id}:navigation:pending_chat_close_acknowledgements"),
        &to_json(&state.pending_chat_close_acknowledgements)?,
    )?;
    set_metadata(
        transaction,
        &format!("workspace:{workspace_id}:navigation:closed_card_devices"),
        &to_json(&state.closed_card_devices)?,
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
        &format!("workspace:{workspace_id}:navigation:releasing_terminals"),
        &to_json(&state.releasing_terminals)?,
    )?;
    set_metadata(
        transaction,
        &format!("workspace:{workspace_id}:navigation:deferred_pane_removals"),
        &ordered_map_json(&state.deferred_pane_removals)?,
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
    let history_chat_readers = state
        .history_chat_readers
        .iter()
        .filter(|(card, reader)| {
            state.local_only_cards.contains(card)
                && open_chats
                    .get(*card)
                    .is_some_and(|source| source.id == reader.id())
        })
        .collect::<BTreeMap<_, _>>();
    set_metadata(
        transaction,
        &format!("workspace:{workspace_id}:navigation:history_chat_readers"),
        &to_json(&history_chat_readers)?,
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
                            .is_some_and(|queue| !queue.queue.messages.is_empty()))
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
    let mut card_ids: HashSet<CardId> = cards.into_keys().collect();
    for (device, layout) in &state.device_layouts {
        validate_device_layout(*device, layout, &card_ids, &channel_ids)?;
        card_ids.extend(layout.cards.iter().map(|card| card.id));
        channel_ids.extend(layout.channels.iter().map(|channel| channel.id));
    }
    Ok(())
}

/// What another device's layout has to satisfy, given the panes and channels
/// the window already holds as `taken_cards` and `taken_channels`: none of
/// its own may be among them, since a pane or channel shown for two devices
/// would be classified as either. Within the layout every pane is filed in
/// exactly one of its channels, and each channel lists and focuses only its
/// own panes. A window's focus and active channel are the primary's, so
/// nothing here may be named by them.
fn validate_device_layout(
    device: crate::device::DeviceId,
    layout: &crate::model::DeviceLayout,
    taken_cards: &HashSet<CardId>,
    taken_channels: &BTreeSet<ChannelId>,
) -> Result<()> {
    let mut owners: HashMap<CardId, (&CardState, Option<ChannelId>)> =
        HashMap::with_capacity(layout.cards.len());
    for card in &layout.cards {
        if !card.width_fraction.is_finite() || card.width_fraction <= 0.0 {
            return Err(invalid_state!(
                "device {device} card {} has invalid width fraction {}",
                card.id,
                card.width_fraction
            ));
        }
        if taken_cards.contains(&card.id) || owners.insert(card.id, (card, None)).is_some() {
            return Err(invalid_state!("device {device} repeats card {}", card.id));
        }
    }
    let mut channels = BTreeSet::new();
    for channel in &layout.channels {
        if taken_channels.contains(&channel.id) || !channels.insert(channel.id) {
            return Err(invalid_state!(
                "device {device} repeats channel {}",
                channel.id
            ));
        }
        for id in &channel.cards {
            match owners.get_mut(id) {
                Some((_, owner)) if owner.is_none() => *owner = Some(channel.id),
                _ => {
                    return Err(invalid_state!(
                        "device {device} channel {} references missing or multiply owned card {id}",
                        channel.id
                    ));
                }
            }
        }
        if channel.focused.is_some_and(|id| {
            !owners
                .get(&id)
                .is_some_and(|(card, owner)| *owner == Some(channel.id) && card.existence.is_open())
        }) {
            return Err(invalid_state!(
                "device {device} channel {} has invalid focus",
                channel.id
            ));
        }
    }
    if let Some((id, _)) = owners.iter().find(|(_, (_, owner))| owner.is_none()) {
        return Err(invalid_state!("device {device} card {id} is in no channel"));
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

    let StoredDeviceLayouts {
        readable: device_layouts,
        unread: unread_device_layouts,
    } = load_device_layouts(connection, &id.to_string())?;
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
        .map(|value| {
            from_json::<HashMap<CardId, StoredWaitingQueue>>(
                "workspace chat waiting messages",
                &value,
            )
            .map(|queues| {
                queues
                    .into_iter()
                    .map(|(card, queue)| (card, queue.restore()))
                    .collect()
            })
        })
        .transpose()?
        .unwrap_or_default(),
        chat_update_held: metadata(
            connection,
            &format!("workspace:{id}:navigation:chat_update_held"),
        )?
        .map(|value| from_json("workspace prompts held for an update", &value))
        .transpose()?
        .unwrap_or_default(),
        recovered_chat_prompts: metadata(
            connection,
            &format!("workspace:{id}:navigation:recovered_chat_prompts"),
        )?
        .map(|value| from_json("workspace recovered chat prompts", &value))
        .transpose()?
        .unwrap_or_default(),
        kept_chat_drafts: metadata(
            connection,
            &format!("workspace:{id}:navigation:kept_chat_drafts"),
        )?
        .map(|value| {
            from_json::<HashMap<CardId, StoredKeptChatDraft>>(
                "workspace closed chat drafts",
                &value,
            )
            .map(|drafts| {
                drafts
                    .into_iter()
                    .map(|(card, draft)| (card, draft.restore()))
                    .collect()
            })
        })
        .transpose()?
        .unwrap_or_default(),
        stopping_chats: metadata(
            connection,
            &format!("workspace:{id}:navigation:stopping_chats"),
        )?
        .map(|value| from_json("closed chats still stopping", &value))
        .transpose()?
        .unwrap_or_default(),
        device_layouts,
        unread_device_layouts,
        pending_chat_close_acknowledgements: metadata(
            connection,
            &format!("workspace:{id}:navigation:pending_chat_close_acknowledgements"),
        )?
        .map(|value| from_json("pending chat close acknowledgements", &value))
        .transpose()?
        .unwrap_or_default(),
        closed_card_devices: metadata(
            connection,
            &format!("workspace:{id}:navigation:closed_card_devices"),
        )?
        .map(|value| from_json("closed card devices", &value))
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
        releasing_terminals: metadata(
            connection,
            &format!("workspace:{id}:navigation:releasing_terminals"),
        )?
        .map(|value| from_json("terminals still releasing", &value))
        .transpose()?
        .unwrap_or_default(),
        deferred_pane_removals: metadata(
            connection,
            &format!("workspace:{id}:navigation:deferred_pane_removals"),
        )?
        .map(|value| from_json("pane removals waiting for their views", &value))
        .transpose()?
        .unwrap_or_default(),
        local_only_cards: metadata(
            connection,
            &format!("workspace:{id}:navigation:local_only_cards"),
        )?
        .map(|value| from_json("local-only pane identities", &value))
        .transpose()?
        .unwrap_or_default(),
        history_chat_readers: metadata(
            connection,
            &format!("workspace:{id}:navigation:history_chat_readers"),
        )?
        .map(|value| from_json("read-only chat readers", &value))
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

/// Where a workspace keeps what it shows of other devices.
fn device_layouts_key(workspace_id: &str) -> String {
    format!("workspace:{workspace_id}:device_layouts")
}

/// What a workspace stores of other devices' layouts, as this build reads it.
struct StoredDeviceLayouts {
    /// Each readable, non-empty layout.
    readable: BTreeMap<crate::device::DeviceId, crate::model::DeviceLayout>,
    /// How many devices' layouts could not be read.
    unread: usize,
}

/// What workspace `workspace_id` shows of other devices. Each device's layout
/// is read on its own, so one that a newer build wrote, or that is damaged,
/// costs only where that device's panes were shown: the window opens without
/// them rather than without every device's, and the stored layout stays for
/// a build that can read it (see [`save_device_layouts`]). An entry under a
/// key that names no device, or a stored value that is not a map of layouts
/// at all, is no build's: it is discarded.
fn load_device_layouts(connection: &Connection, workspace_id: &str) -> Result<StoredDeviceLayouts> {
    let mut layouts = StoredDeviceLayouts {
        readable: BTreeMap::new(),
        unread: 0,
    };
    let Some(value) = metadata(connection, &device_layouts_key(workspace_id))? else {
        return Ok(layouts);
    };
    let stored = match serde_json::from_str::<serde_json::Map<String, Value>>(&value) {
        Ok(stored) => stored,
        Err(error) => {
            tracing::error!(%error, "discarded other devices' saved layouts");
            layouts.unread = 1;
            return Ok(layouts);
        }
    };
    for (device, layout) in stored {
        if device.parse::<crate::device::DeviceId>().is_err() {
            // No window can hold a layout under it, so no build can let go
            // of it: it is dropped here, and by the next save.
            tracing::error!(%device, "discarded a saved layout of no device");
            continue;
        }
        match read_device_layout(&device, &layout) {
            Ok((_, layout)) if layout.is_empty() => {}
            Ok((device, layout)) => {
                layouts.readable.insert(device, layout);
            }
            Err(error) => {
                tracing::warn!(%device, %error, "kept a device's saved layout this build cannot read");
                layouts.unread += 1;
            }
        }
    }
    Ok(layouts)
}

fn read_device_layout(
    device: &str,
    layout: &Value,
) -> std::result::Result<(crate::device::DeviceId, crate::model::DeviceLayout), String> {
    let device = device
        .parse()
        .map_err(|error: uuid::Error| error.to_string())?;
    let layout =
        crate::model::DeviceLayout::deserialize(layout).map_err(|error| error.to_string())?;
    Ok((device, layout))
}

/// Leaves out of `manifest` each other device's layout that does not fit
/// beside the primary's panes and channels, or an earlier device's, and
/// returns how many. Such a layout is no build's to write, so it is not kept.
fn admit_device_layouts(manifest: &mut WorkspaceManifest) -> usize {
    let mut cards: HashSet<CardId> = manifest.cards.iter().map(|card| card.id).collect();
    let mut channels: BTreeSet<ChannelId> =
        manifest.channels.iter().map(|channel| channel.id).collect();
    let before = manifest.device_layouts.len();
    manifest.device_layouts.retain(|device, layout| {
        if let Err(error) = validate_device_layout(*device, layout, &cards, &channels) {
            tracing::error!(%error, "left out a device's saved layout");
            return false;
        }
        cards.extend(layout.cards.iter().map(|card| card.id));
        channels.extend(layout.channels.iter().map(|channel| channel.id));
        true
    });
    before - manifest.device_layouts.len()
}

/// Stores what `state` shows of other devices under `key`. Layouts of
/// devices the window holds none for, and that this build could not read,
/// are kept as stored, so a build that can read them still finds them; a
/// layout the window does hold, or has let go of, is the window's to write.
/// What names no device, or is no map of layouts, is not kept. Empty layouts
/// are not stored. The value is only rewritten when it changes.
fn save_device_layouts(
    transaction: &Transaction<'_>,
    key: &str,
    state: &WorkspaceState,
) -> Result<()> {
    let Some(value) = metadata(transaction, key)? else {
        if state
            .device_layouts
            .values()
            .all(crate::model::DeviceLayout::is_empty)
        {
            return Ok(());
        }
        return set_metadata(transaction, key, &to_json(&held_layouts(state)?)?);
    };
    let mut stored: BTreeMap<String, Value> =
        serde_json::from_str::<serde_json::Map<String, Value>>(&value)
            .into_iter()
            .flatten()
            .filter(|(device, layout)| {
                device
                    .parse::<crate::device::DeviceId>()
                    .is_ok_and(|device| !state.device_layouts.contains_key(&device))
                    && read_device_layout(device, layout).is_err()
            })
            .collect();
    stored.extend(held_layouts(state)?);
    if stored.is_empty() {
        transaction
            .prepare_cached("DELETE FROM metadata WHERE key = ?1")?
            .execute([key])?;
        return Ok(());
    }
    set_metadata(transaction, key, &to_json(&stored)?)
}

/// The non-empty layouts `state` holds, keyed as stored.
fn held_layouts(state: &WorkspaceState) -> Result<BTreeMap<String, Value>> {
    state
        .device_layouts
        .iter()
        .filter(|(_, layout)| !layout.is_empty())
        .map(|(device, layout)| Ok((device.to_string(), serde_json::to_value(layout)?)))
        .collect()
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
