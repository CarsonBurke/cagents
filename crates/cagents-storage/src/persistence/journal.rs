//! Durable operation rows and the atomic journal writes they support.

use super::*;
use crate::storage_contract::WorktreeJournalStore;
use serde_json::Value;

impl StateStore {
    pub fn begin_operation(&self, operation: &PendingOperation) -> Result<()> {
        self.begin_operation_replacing_worktree_creations(operation, &[])
    }

    /// Release the confirmed prior creations in the same transaction that
    /// reserves the replacement. The caller checks which journals belong to
    /// the missing worktree. A stale snapshot cannot release a changed row.
    fn begin_operation_replacing_worktree_creations(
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
}

impl WorktreeJournalStore for StateStore {
    fn begin_operation_replacing_worktree_creations(
        &self,
        operation: &PendingOperation,
        prior_creations: &[PendingOperation],
    ) -> Result<()> {
        Self::begin_operation_replacing_worktree_creations(self, operation, prior_creations)
    }

    fn release_worktree_creation(&self, id: OperationId) -> Result<()> {
        Self::release_worktree_creation(self, id)
    }

    fn update_operation(
        &self,
        id: OperationId,
        expected_payload: &Value,
        payload: &Value,
        status: PendingOperationStatus,
    ) -> Result<()> {
        Self::update_operation(self, id, expected_payload, payload, status)
    }

    fn journaled_worktree_operations(&self) -> Result<Vec<PendingOperation>> {
        Self::journaled_worktree_operations(self)
    }

    fn journaled_worktree_operation(&self, id: OperationId) -> Result<Option<PendingOperation>> {
        Self::journaled_worktree_operation(self, id)
    }
}
