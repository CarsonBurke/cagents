use crate::model::OperationId;
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingOperationStatus {
    Pending,
    NeedsReconciliation,
    Applied,
    RolledBack,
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

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct WorktreeJournalViolation {
    pub check: &'static str,
    pub message: String,
}

/// The durability operations the worktree service needs from its journal.
/// The store owns admission, atomic replacement and compare-and-swap.
pub trait WorktreeOperationStore {
    type Error: std::error::Error + From<serde_json::Error> + From<WorktreeJournalViolation>;

    fn begin_operation(&self, operation: &PendingOperation) -> Result<(), Self::Error>;

    /// Admit `operation` and release the matching `creations` atomically.
    fn begin_operation_replacing_worktree_creations(
        &self,
        operation: &PendingOperation,
        creations: &[PendingOperation],
    ) -> Result<(), Self::Error>;

    /// Replace the payload only while the row still equals `expected`.
    fn update_operation(
        &self,
        id: OperationId,
        expected: &Value,
        payload: &Value,
        status: PendingOperationStatus,
    ) -> Result<(), Self::Error>;

    fn release_worktree_creation(&self, id: OperationId) -> Result<(), Self::Error>;

    fn journaled_worktree_operations(&self) -> Result<Vec<PendingOperation>, Self::Error>;

    fn journaled_worktree_operation(
        &self,
        id: OperationId,
    ) -> Result<Option<PendingOperation>, Self::Error>;
}
