use crate::digest::sha256_hex;
#[cfg(any(not(feature = "ui"), test))]
use std::time::Instant;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs::{File, OpenOptions},
    io,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    str::FromStr,
    sync::{
        Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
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
        BootId, BrowserRestoreFidelity, BrowserSession, CardId, CardKind, CardState, ChannelId,
        Existence, HostSessionProof, KeptChatDraft, OperationId, ProjectChannel, ProjectId,
        ProjectState, SavedQueue, TerminalContinuity, TerminalId, TerminalSession, Tombstone,
        TranscriptMetadata, WorkspaceDestination, WorkspaceId, WorkspaceState, WorktreeId,
        WorktreeState, normalize_project_channels,
    },
    secure_file::{
        migrate_existing_private_file, prepare_private_directory, validate_and_privatize_open_file,
    },
    terminal::{DEFAULT_TRANSCRIPT_MAX_BYTES, TRANSCRIPT_TRUNCATED_MARKER},
};

pub use crate::project_sessions::SavedSessionOwner;
pub use crate::repository::{PendingOperation, PendingOperationStatus};
pub use carried::{Carried, CarriedBarrier, CarriedKey, CarriedState, LentCarried};
#[cfg(feature = "ui")]
pub(crate) use damaged::replace_damaged;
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
    pub chat_drafts_sending: HashMap<CardId, crate::model::SentAfter>,
    pub chat_draft_models: HashMap<CardId, crate::model::ChatDraftModel>,
    pub chat_next_choices: HashMap<CardId, crate::model::ChatNextChoices>,
    pub chat_waiting_messages: HashMap<CardId, crate::model::SavedQueue>,
    pub chat_update_held: HashMap<CardId, Vec<crate::model::UpdateHeldPrompt>>,
    /// What of `chat_drafts` waits in `chat_update_held` instead, until
    /// [`held_queue::unfold`] puts it there.
    pub(super) chat_reader_held: HashMap<CardId, held_queue::ReaderHeld>,
    pub chat_unconfirmed: HashMap<CardId, Vec<crate::model::UnconfirmedMessage>>,
    pub recovered_chat_prompts: Vec<crate::model::RecoveredChatPrompts>,
    pub kept_chat_drafts: HashMap<CardId, crate::model::KeptChatDraft>,
    pub unsent_text: crate::model::UnsentText,
    pub stopping_chats: Vec<crate::model::StoppingChat>,
    pub device_layouts: BTreeMap<crate::device::DeviceId, crate::model::DeviceLayout>,
    /// How many devices' stored layouts this build could not read. Storage
    /// keeps them; see [`save_device_layouts`].
    pub unread_device_layouts: usize,
    pub pending_chat_close_acknowledgements: crate::model::PendingChatCloseAcknowledgements,
    pub closed_card_devices: BTreeMap<CardId, crate::device::DeviceId>,
    pub pending_chat_pane_removals: HashMap<CardId, crate::chat::Session>,
    pub pending_pane_closes: HashMap<CardId, crate::workspace_model::views::PendingPaneClose>,
    pub releasing_terminals: Vec<crate::model::ReleasingTerminal>,
    pub deferred_pane_removals:
        std::collections::HashMap<crate::model::CardId, crate::model::DeferredPaneRemoval>,
    pub agent_updates: BTreeMap<CardId, Option<(ProjectId, WorktreeId)>>,
    pub workspace_history: Vec<WorkspaceDestination>,
    pub bot_pages: BTreeSet<uuid::Uuid>,
    pub bot_runs: BTreeSet<CardId>,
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
#[derive(Clone, PartialEq, Deserialize, Serialize)]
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
#[derive(Clone, PartialEq, Deserialize, Serialize)]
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

/// The messages not confirmed of a closed chat, saved beside its kept draft
/// as well. A build from before they existed drops them from the draft it
/// saves again, but leaves this alone.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct StoredKeptUnconfirmed {
    messages: Vec<crate::model::UnconfirmedMessage>,
    closed_at_unix_ms: i64,
}

impl StoredKeptUnconfirmed {
    fn for_save(drafts: &HashMap<CardId, KeptChatDraft>) -> HashMap<CardId, Self> {
        drafts
            .iter()
            .filter(|(_, draft)| !draft.unconfirmed.is_empty())
            .map(|(card, draft)| {
                (
                    *card,
                    Self {
                        messages: draft.unconfirmed.clone(),
                        closed_at_unix_ms: draft.closed_at_unix_ms,
                    },
                )
            })
            .collect()
    }

    /// Gives `drafts` back what such a build dropped from them.
    fn restore(stored: HashMap<CardId, Self>, drafts: &mut HashMap<CardId, KeptChatDraft>) {
        for (card, kept) in stored {
            let draft = drafts.entry(card).or_insert_with(|| KeptChatDraft {
                closed_at_unix_ms: kept.closed_at_unix_ms,
                ..KeptChatDraft::default()
            });
            if draft.unconfirmed.is_empty() {
                draft.unconfirmed = kept.messages;
            }
        }
    }
}

fn drafted_queues_key(workspace: &str) -> String {
    format!("workspace:{workspace}:navigation:drafted_chat_queues")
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
    /// Whether this commit wrote any row to SQLite (cards, navigation metadata,
    /// workspace generation, or carried mark). No-op snapshots need no flush.
    pub wrote: bool,
    /// Whether this commit changed any user-authored text or queue state
    /// (drafts, attachments, waiting/held/unconfirmed messages, kept drafts,
    /// unsent text, or returned chat queues) that must survive a power cut.
    pub user_authored_changed: bool,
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
    settled_metadata: HashMap<WorkspaceId, SettledWorkspaceMetadata>,
}

/// Per-field snapshot of the workspace metadata last committed by this
/// connection, guarded by SQLite's `PRAGMA data_version`, the connection's
/// `total_changes()`, and the workspace's stored generation.
///
/// Unchanged metadata fields skip `BTreeMap` cloning, JSON serialization, and
/// `SELECT value FROM metadata WHERE key = ?1` on subsequent saves. Any
/// external write (`data_version`), direct SQL write on this connection
/// (`total_changes`), generation advance, or transaction rollback cleanly
/// invalidates the cached snapshot.
struct SettledWorkspaceMetadata {
    data_version: i64,
    total_changes: u64,
    workspace_generation: u64,
    active_worktree: Option<PathBuf>,
    worktree_focus: HashMap<PathBuf, CardId>,
    project_order: Vec<ProjectId>,
    channels: Vec<ProjectChannel>,
    active_channel: Option<ChannelId>,
    card_scopes: HashMap<CardId, PathBuf>,
    workspace_history: Vec<WorkspaceDestination>,
    bot_pages: BTreeSet<uuid::Uuid>,
    bot_runs: BTreeSet<CardId>,
    agent_updates: BTreeMap<CardId, Option<(ProjectId, WorktreeId)>>,
    unrestored: BTreeSet<CardId>,
    chat_drafts: HashMap<CardId, String>,
    chat_draft_attachments: HashMap<CardId, Vec<crate::chat::Attachment>>,
    chat_draft_deliveries: HashMap<CardId, crate::model::ChatDraftDelivery>,
    chat_drafts_sending: HashMap<CardId, crate::model::SentAfter>,
    chat_draft_models: HashMap<CardId, crate::model::ChatDraftModel>,
    chat_next_choices: HashMap<CardId, crate::model::ChatNextChoices>,
    chat_waiting_messages: HashMap<CardId, StoredWaitingQueue>,
    chat_update_held: HashMap<CardId, Vec<crate::model::UpdateHeldPrompt>>,
    chat_reader_held: HashMap<CardId, held_queue::ReaderHeld>,
    chat_unconfirmed: HashMap<CardId, Vec<crate::model::UnconfirmedMessage>>,
    recovered_chat_prompts: Vec<crate::model::RecoveredChatPrompts>,
    kept_chat_unconfirmed: HashMap<CardId, StoredKeptUnconfirmed>,
    kept_chat_drafts: HashMap<CardId, StoredKeptChatDraft>,
    unsent_text: crate::model::UnsentText,
    stopping_chats: Vec<crate::model::StoppingChat>,
    device_layouts: BTreeMap<crate::device::DeviceId, crate::model::DeviceLayout>,
    pending_chat_close_acknowledgements: crate::model::PendingChatCloseAcknowledgements,
    closed_card_devices: BTreeMap<CardId, crate::device::DeviceId>,
    pending_chat_pane_removals: HashMap<CardId, crate::chat::Session>,
    pending_pane_closes: HashMap<CardId, crate::workspace_model::views::PendingPaneClose>,
    releasing_terminals: Vec<crate::model::ReleasingTerminal>,
    deferred_pane_removals: HashMap<CardId, crate::model::DeferredPaneRemoval>,
    repository_navigation: HashMap<CardId, crate::model::RepositoryNavigation>,
    workspace_model_identity: Option<uuid::Uuid>,
    pending_chat_admissions: HashMap<CardId, crate::chat::Session>,
    local_only_cards: HashSet<CardId>,
    history_chat_readers: HashMap<CardId, crate::model::SavedHistoryChat>,
    pending_terminal_creations: HashSet<CardId>,
}

fn sqlite_data_version(connection: &Connection) -> Result<i64> {
    Ok(connection.pragma_query_value(None, "data_version", |row| row.get(0))?)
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
    /// Whether the saved window view is one this build can't read and has
    /// not kept a copy of; see [`Self::keep_unread_window_view`].
    unread_window_view: AtomicBool,
    /// Device and inode of the `-wal` file whose parent directory entry has
    /// already been synced, kept outside `inner` so `sync_log` never contends
    /// with readers or writers on the happy path.
    synced_wal_inode: Mutex<Option<(u64, u64)>>,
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
    /// What was typed and not sent stays with the window it was typed in: in
    /// both, it could be sent from both. So does a message waiting in a chat,
    /// which goes by itself: the copy would send it after this window had, or
    /// after its reader took it back here. One stored in the chat's draft (see
    /// `held_queue`) is copied as that draft, which only its reader sends.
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
        Connection::open_with_flags(
            crate::secure_file::sqlite_path(temporary.path()),
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?
        .execute(
            "DELETE FROM metadata WHERE key LIKE ?1 OR key LIKE ?2 OR key LIKE ?3",
            [
                unsent_text_key("%"),
                "workspace:%:navigation:chat_update_held".into(),
                "workspace:%:navigation:chat_reader_held".into(),
            ],
        )?;
        temporary.as_file().sync_all()?;
        temporary
            .persist_noclobber(destination)
            .map_err(|error| StoreError::Io(error.error))?;
        File::open(parent)?.sync_all()?;
        Ok(())
    }

    /// The generation `workspace` is stored at, what the save that made it
    /// says of [`Carried`], and the same for the window's view.
    fn carried_marks(&self, workspace: WorkspaceId) -> Result<carried::Saved> {
        let mut inner = self.lock_inner()?;
        ensure_open(&inner)?;
        // All of the same read snapshot.
        let transaction = inner.connection.transaction()?;
        let workspace = workspace.to_string();
        let generation = transaction
            .query_row(
                "SELECT generation FROM workspaces WHERE workspace_id = ?1",
                [&workspace],
                |row| row.get(0),
            )
            .optional()?
            .map_or(Ok(0), |generation| {
                i64_to_u64(generation, "stored generation")
            })?;
        let mark = CarriedMark::read(&transaction, &workspace)?;
        let view = metadata(&transaction, "window_view_v1")?;
        let view_digest = WindowViewMark::digest_of(view.as_deref());
        let view_mark = WindowViewMark::read(&transaction)?;
        Ok(carried::Saved {
            generation,
            mark,
            view_digest,
            view_mark,
        })
    }

    fn set_carried_marks(
        &self,
        workspace: WorkspaceId,
        mark: Option<CarriedMark>,
        view_mark: Option<&WindowViewMark>,
    ) -> Result<()> {
        let mut inner = self.lock_inner()?;
        ensure_open(&inner)?;
        let transaction = inner
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(mark) = mark {
            mark.write(&transaction, &workspace.to_string())?;
        }
        if let Some(view_mark) = view_mark {
            view_mark.write(&transaction)?;
        }
        transaction.commit()?;
        Ok(())
    }

    pub fn load_window_view(&self) -> Result<Option<String>> {
        let inner = self.lock_inner()?;
        ensure_open(&inner)?;
        metadata(&inner.connection, "window_view_v1")
    }

    /// Says that this build can't read the saved window view. The next save
    /// keeps it beside the one that replaces it, or saves nothing. Only the
    /// latest such view is kept.
    pub fn keep_unread_window_view(&self) {
        self.unread_window_view.store(true, Ordering::Release);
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
        self.save_window_view_carried(value, None)
    }

    /// Saves the window's view, noting up to which [`Carried`] change it has
    /// when `carried` is `Some`. A save without it leaves any prior mark
    /// disagreeing with the stored view.
    pub fn save_window_view_carried(&self, value: &str, carried: Option<u64>) -> Result<()> {
        let mut inner = self.lock_inner()?;
        ensure_open(&inner)?;
        let transaction = inner
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if self.unread_window_view.load(Ordering::Acquire) {
            // Copied by SQLite, since it may not even be text to read.
            transaction.execute(
                "INSERT INTO metadata (key, value)
                 SELECT 'unread_window_view_v1', value FROM metadata
                 WHERE key = 'window_view_v1'
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                [],
            )?;
        }
        set_metadata(&transaction, "window_view_v1", value)?;
        if let Some(changes) = carried {
            WindowViewMark {
                digest: WindowViewMark::digest_of(Some(value)),
                changes,
            }
            .write(&transaction)?;
        }
        transaction.commit()?;
        self.unread_window_view.store(false, Ordering::Release);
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
                settled_metadata: HashMap::new(),
                connection,
                closed: false,
            }),
            path: path.to_path_buf(),
            boot_id,
            recovery,
            unread_window_view: AtomicBool::new(false),
            synced_wal_inode: Mutex::new(None),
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
            settled_metadata,
            ..
        } = &mut *inner;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (commit, next_metadata) = save_workspace_transaction_cached(
            &transaction,
            state,
            base,
            offered_cards,
            settled_metadata.get(&state.id),
            true,
            false,
            handoffs,
        )?;
        // A conversion defers its foreign keys, so a violation it caused would
        // surface here, attributed to no card. It cannot arise in practice:
        // the terminal and its transcript metadata move together.
        transaction.commit()?;
        // Only commit cached metadata AFTER SQLite commits so a rolled-back
        // transaction can never poison the cache.
        let total_changes = connection.total_changes();
        if let Some(mut next_metadata) = next_metadata {
            next_metadata.workspace_generation = commit.generation;
            next_metadata.total_changes = total_changes;
            settled_metadata.insert(state.id, next_metadata);
        } else if let Some(cached) = settled_metadata.get_mut(&state.id) {
            cached.workspace_generation = commit.generation;
            cached.total_changes = total_changes;
        }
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
        CarriedMark::follow(&transaction, &workspace_id, base.workspace, generation)?;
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
            wrote: true,
            user_authored_changed: false,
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
            settled_metadata,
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
        let (mut commit, next_metadata) = save_workspace_transaction_cached(
            &transaction,
            &prepared,
            SnapshotBase {
                workspace: base.workspace,
                cards: &generations,
            },
            offered_cards,
            settled_metadata.get(&prepared.id),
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
        let total_changes = connection.total_changes();
        if let Some(mut next_metadata) = next_metadata {
            next_metadata.workspace_generation = commit.generation;
            next_metadata.total_changes = total_changes;
            settled_metadata.insert(prepared.id, next_metadata);
        } else if let Some(cached) = settled_metadata.get_mut(&prepared.id) {
            cached.workspace_generation = commit.generation;
            cached.total_changes = total_changes;
        }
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

    /// Lets a chat or terminal card the person closed be saved open as a chat
    /// again, because something new reopened its pane.
    ///
    /// A snapshot can't tell that from an old copy of the card, so it never
    /// reopens an explicit close. This turns the stored close into one
    /// [`card_may_return_as_chat`] accepts (still subject to conversion checks
    /// when a closed terminal returns as a chat); the card stays closed until
    /// a snapshot shows it open, and closing it again is as final as before. A
    /// card stored open, archived, of another kind, or not at all, is left
    /// alone.
    pub fn retract_chat_close(&self, card_id: CardId) -> Result<()> {
        let mut inner = self.lock_inner()?;
        ensure_open(&inner)?;
        let StoreInner {
            connection,
            offered_cards,
            ..
        } = &mut *inner;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        retract_chat_close_transaction(&transaction, card_id)?;
        transaction.commit()?;
        // The row keeps its generation, by which a refused close is recognized
        // when it is offered again. That close now has something to store.
        offered_cards.refused.remove(&card_id);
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
        if source.native_continuity.is_retained_actor()
            || replacement.native_continuity.is_retained_actor()
            || !(crate::chat::is_upgrade_recovery(source, replacement)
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
        let content = content.ok_or_else(|| StoreError::CorruptRow {
            field: "chat card".into(),
            reason: "The recovery source has no payload".into(),
        })?;
        let stored: crate::chat::Session = from_json("chat card", &content)?;
        if &stored == replacement {
            return Ok(());
        }
        if &stored != source {
            return Err(invalid_state!(
                "The saved conversation changed before recovery committed"
            ));
        }
        let merged = keep_unknown_with(&content, &stored, replacement)?;
        transaction.execute(
            "UPDATE cards SET content_json = ?1, updated_at_unix_ms = ?2 WHERE card_id = ?3",
            params![merged, now_unix_ms(), card_id.to_string()],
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
        // A receipt verifies retries without retaining another hidden copy of
        // draft text or account configuration after an explicit discard.
        let digest = sha256_hex(to_json(copy)?.as_bytes());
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
                wrote: false,
                user_authored_changed: false,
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
        set_metadata(
            &transaction,
            &format!("workspace:{workspace}:navigation:chat_drafts"),
            &ordered_map_json(&manifest.chat_drafts)?,
        )?;
        set_map_metadata(
            &transaction,
            &format!("workspace:{workspace}:navigation:chat_draft_attachments"),
            &manifest.chat_draft_attachments,
        )?;
        set_map_metadata(
            &transaction,
            &format!("workspace:{workspace}:navigation:chat_draft_models"),
            &manifest.chat_draft_models,
        )?;
        set_metadata(
            &transaction,
            &format!("workspace:{workspace}:navigation:local_only_cards"),
            &ordered_set_json(&manifest.local_only_cards)?,
        )?;
        set_map_metadata(
            &transaction,
            &format!("workspace:{workspace}:navigation:pending_chat_admissions"),
            &manifest.pending_chat_admissions,
        )?;
        set_json_metadata(
            &transaction,
            &format!("workspace:{workspace}:navigation:{CHANNELS_FIELD}"),
            &state.channels,
        )?;
        set_metadata(
            &transaction,
            &format!("workspace:{workspace}:navigation:card_scopes"),
            &ordered_map_json(&state.card_scopes)?,
        )?;
        set_metadata(&transaction, &receipt_key, &digest)?;
        let next = next_generation(generation, "workspace", copy.workspace)?;
        CarriedMark::follow(&transaction, &workspace, generation, next)?;
        transaction.execute("UPDATE workspaces SET generation = ?1, updated_at_unix_ms = ?2 WHERE workspace_id = ?3", params![u64_to_i64(next, "workspace generation")?, now_unix_ms(), &workspace])?;
        let mut card_generations = existing
            .into_iter()
            .map(|(id, card)| (id, card.generation))
            .collect::<BTreeMap<_, _>>();
        card_generations.insert(copy.copy.id, card_generation);
        transaction.commit()?;
        inner.settled_metadata.remove(&copy.workspace);
        Ok(WorkspaceCommit {
            generation: next,
            card_generations,
            refused: Vec::new(),
            wrote: true,
            user_authored_changed: true,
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
        inner.settled_metadata.remove(&id);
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
    /// it. What was written in such a chat and not sent stays stored with it,
    /// and is in the state returned for a pane that shows the chat again.
    /// Where it sits in the workspace is not kept: the window's channels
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
        inner.settled_metadata.remove(&id);
        let transaction = inner.connection.transaction()?;
        let Some(mut manifest) = load_workspace_manifest_connection(&transaction, id)? else {
            return Ok(None);
        };
        held_queue::unfold(&mut manifest);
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
        // Only this workspace can vouch for the individual messages that
        // reached its drafts. A missing or unreadable entry settles nothing
        // without discarding other cards' valid proofs.
        let mut drafted: HashMap<CardId, crate::model::SavedDraftedQueue> =
            metadata(&transaction, &drafted_queues_key(&id.to_string()))?
                .and_then(|json| {
                    serde_json::from_str::<HashMap<String, serde_json::Value>>(&json).ok()
                })
                .map(|entries| {
                    entries
                        .into_iter()
                        .filter_map(|(card_key, value)| {
                            let card = serde_json::from_value::<CardId>(serde_json::Value::String(
                                card_key,
                            ))
                            .ok()?;
                            let saved =
                                serde_json::from_value::<crate::model::SavedDraftedQueue>(value)
                                    .ok()?;
                            Some((card, saved))
                        })
                        .collect()
                })
                .unwrap_or_default();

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
            carried: None,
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
            chat_drafts_sending: manifest.chat_drafts_sending,
            chat_draft_models: manifest.chat_draft_models,
            chat_next_choices: manifest.chat_next_choices,
            chat_waiting_messages: manifest.chat_waiting_messages,
            chat_update_held: manifest.chat_update_held,
            chat_unconfirmed: manifest.chat_unconfirmed,
            recovered_chat_prompts: manifest.recovered_chat_prompts,
            kept_chat_drafts: manifest.kept_chat_drafts,
            unsent_text: manifest.unsent_text,
            returned_chat_queues,
            drafted_chat_queues: Default::default(),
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
            bot_pages: manifest.bot_pages,
            bot_runs: manifest.bot_runs,
            repository_navigation: manifest.repository_navigation,
            workspace_model_identity: manifest.workspace_model_identity,
            local_only_cards: manifest.local_only_cards,
            history_chat_readers: manifest.history_chat_readers,
            pending_chat_admissions: manifest.pending_chat_admissions,
            pending_terminal_creations: manifest.pending_terminal_creations,
        };
        let open_chats = state.cards.open_chats();
        state
            .pending_chat_admissions
            .retain(|id, source| open_chats.get(id).is_some_and(|open| **open == *source));
        state.settle_unsent(|card| unrestored.contains_key(card), now_unix_ms());
        if !drafted.is_empty() {
            let accepted = state
                .cards
                .iter()
                .filter_map(|card| {
                    let receipt = drafted.remove(&card.id)?.restore(&state, card)?;
                    Some((card.id, receipt))
                })
                .collect::<HashMap<_, _>>();
            state.drafted_chat_queues = accepted.into();
        }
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
        drop(inner);
        self.sync_log()?;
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
        drop(inner);
        self.sync_log()?;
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
        drop(inner);
        self.sync_log()?;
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
        drop(inner);
        self.sync_log()?;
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
        mark_clean_shutdown(&mut inner.connection)?;
        // Fold the WAL back into the database and reset it to zero length.
        // Without this the sidecar keeps its high-water mark forever — a 400 KB
        // database was shipping a 4 MB WAL — and when another reader blocks
        // the checkpoint, the uncheckpointed WAL frames (including the clean
        // shutdown marker) still have to be synced so they survive power loss.
        let checkpointed = checkpoint_wal(&inner.connection);
        inner.closed = true;
        drop(inner);
        if !checkpointed {
            self.sync_log()?;
        }
        Ok(())
    }

    /// Waits until everything committed so far would survive a power loss.
    ///
    /// Holds neither this store's lock nor any of SQLite's, which are on the
    /// database and its shared memory rather than on the log. So a slow disk
    /// keeps only the caller waiting. A checkpoint that restarts the log
    /// meanwhile has synced it, then the database, before it does.
    pub fn sync_log(&self) -> Result<()> {
        use std::os::unix::fs::MetadataExt;

        let log = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(sqlite_sidecar_path(&self.path, "-wal"))
        {
            // Folded into the database, which is synced as that is done.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if let Ok(mut synced) = self.synced_wal_inode.lock() {
                    *synced = None;
                }
                return Ok(());
            }
            log => log?,
        };
        let metadata = log.metadata()?;
        let wal_id = (metadata.dev(), metadata.ino());
        log.sync_data().map_err(|error| {
            // The kernel reports a failed write once and may take the lost
            // pages for written, so syncing again would prove nothing. Folding
            // the log into the database writes them anew.
            if let Ok(inner) = self.lock_inner()
                && !inner.closed
            {
                let _ = checkpoint_wal(&inner.connection);
            }
            StoreError::Io(error)
        })?;
        let needs_parent_sync = {
            let synced = self
                .synced_wal_inode
                .lock()
                .map_err(|_| StoreError::MutexPoisoned)?;
            *synced != Some(wal_id)
        };
        if needs_parent_sync {
            sync_parent_directory(&self.path)?;
            let mut synced = self
                .synced_wal_inode
                .lock()
                .map_err(|_| StoreError::MutexPoisoned)?;
            *synced = Some(wal_id);
        }
        Ok(())
    }

    #[cfg(all(test, feature = "ui"))]
    pub(crate) fn clear_synced_wal_inode_for_test(&self) {
        *self.synced_wal_inode.lock().unwrap() = None;
    }

    #[cfg(all(test, feature = "ui"))]
    pub(crate) fn synced_wal_inode_for_test(&self) -> Option<(u64, u64)> {
        *self.synced_wal_inode.lock().unwrap()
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
        let _ = checkpoint_wal(&inner.connection);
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
            let _ = checkpoint_wal(&inner.connection);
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
/// returning whether every WAL frame was checkpointed without contention.
///
/// Checkpointing is housekeeping when a caller has already synced the WAL, or
/// will sync it on a `false` return: `PRAGMA wal_checkpoint` reports a reader
/// race in its `busy` column instead of failing, which is why the row is read.
fn checkpoint_wal(connection: &Connection) -> bool {
    let outcome = connection.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, i64>(2)?,
        ))
    });
    match outcome {
        Ok((0, frames, checkpointed)) if frames >= 0 && checkpointed >= frames => {
            tracing::debug!(frames, checkpointed, "checkpointed the session WAL");
            true
        }
        Ok((_, frames, checkpointed)) => {
            tracing::warn!(
                frames,
                checkpointed,
                "session WAL checkpoint was blocked by another reader; the WAL was left in place"
            );
            false
        }
        Err(error) => {
            tracing::warn!(%error, "session WAL checkpoint failed");
            false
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

/// Whether SQLite found the file itself damaged, rather than something wrong
/// with what is stored in it.
pub(crate) fn is_damaged(error: &StoreError) -> bool {
    match error {
        StoreError::Card { error, .. } => is_damaged(error),
        StoreError::Sqlite(error) => crate::damaged_database::is_damage(error),
        _ => false,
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

fn sync_parent_directory(path: &Path) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(parent)?
        .sync_all()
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
        sync_parent_directory(path)?;
    }
    Ok(())
}

fn mark_clean_shutdown(connection: &mut Connection) -> Result<()> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    set_metadata(&transaction, "clean_shutdown", "1")?;
    set_metadata(
        &transaction,
        "last_shutdown_unix_ms",
        &now_unix_ms().to_string(),
    )?;
    transaction.commit()?;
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
    // them. `FULL` additionally survives a kernel panic or power loss, by
    // forcing an fsync on every commit while this store and SQLite's write lock
    // are held, so that a slow disk would keep everyone who reads waiting. The
    // window's writer syncs the log itself after each save, holding neither:
    // see `StateStore::sync_log`. Do not "fix" this back to FULL.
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
