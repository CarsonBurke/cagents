//! The typed journal operations repository orchestration needs from storage.

use std::{io, time::Duration};

use serde_json::Value;
use thiserror::Error;

use crate::model::{CardId, OperationId};

mod refusal;
pub use refusal::{CARD_RESURRECTION, RefusedCheck, Violation};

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
    #[doc(hidden)]
    pub fn corrupt_row(field: impl Into<String>, reason: impl std::fmt::Display) -> Self {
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
    #[doc(hidden)]
    pub fn in_card(self, card: CardId) -> Self {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingOperationStatus {
    Pending,
    NeedsReconciliation,
    Applied,
    RolledBack,
}

impl PendingOperationStatus {
    #[doc(hidden)]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::NeedsReconciliation => "needs_reconciliation",
            Self::Applied => "applied",
            Self::RolledBack => "rolled_back",
        }
    }

    #[doc(hidden)]
    pub fn parse(value: &str) -> Result<Self> {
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

/// Durable operations required by worktree creation and reconciliation.
/// A caller may use an old read of a row as evidence, so implementations must
/// perform comparison and mutation together under their write transaction.
pub trait WorktreeJournalStore {
    fn begin_operation_replacing_worktree_creations(
        &self,
        operation: &PendingOperation,
        prior_creations: &[PendingOperation],
    ) -> Result<()>;

    fn release_worktree_creation(&self, id: OperationId) -> Result<()>;

    fn update_operation(
        &self,
        id: OperationId,
        expected_payload: &Value,
        payload: &Value,
        status: PendingOperationStatus,
    ) -> Result<()>;

    fn journaled_worktree_operations(&self) -> Result<Vec<PendingOperation>>;

    fn journaled_worktree_operation(&self, id: OperationId) -> Result<Option<PendingOperation>>;
}
