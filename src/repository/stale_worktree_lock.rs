//! Recognition and explicit recovery of Git worktree locks left by creation.
use super::*;

/// The owner of a registered worktree's Git lock, as observed at inspection time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorktreeLockStatus {
    Unlocked,
    Foreign,
    Active,
    Stale(OperationId),
    Unknown,
}

struct StaleLock {
    operation: PendingOperation,
    journal: WorktreeJournal,
    lease: crate::instance::OwnedLock,
    checkout: fs_safety::Root,
    admin: fs_safety::Root,
}

impl<E: ProcessExecutor> RepositoryService<E> {
    /// Classifies a local worktree lock against the store that owns the creation
    /// journal. A missing record or unavailable ownership evidence is unknown.
    pub fn classify_worktree_lock(
        &self,
        store: &impl WorktreeOperationStore,
        repository: &Path,
        path: &Path,
        cancellation: &CancellationToken,
    ) -> Result<WorktreeLockStatus, RepositoryError> {
        Ok(
            match self.inspect_worktree_lock(store, repository, path, cancellation)? {
                Ok(stale) => WorktreeLockStatus::Stale(stale.operation.id),
                Err(status) => status,
            },
        )
    }

    /// Clears an explicitly selected stale creation lock. The selection is
    /// checked again, and the operation lease is held until the marker is gone.
    pub fn unlock_stale_worktree(
        &self,
        store: &impl WorktreeOperationStore,
        repository: &Path,
        path: &Path,
        operation: OperationId,
        cancellation: &CancellationToken,
    ) -> Result<(), RepositoryError> {
        let changed = || {
            ValidationError::Io(
                "The worktree changed before its lock could be cleared, so the lock was kept."
                    .into(),
            )
        };
        let mut stale = self
            .inspect_worktree_lock(store, repository, path, cancellation)?
            .map_err(|status| {
                ValidationError::Io(format!("Cannot recover this worktree lock ({status:?})"))
            })?;
        if stale.operation.id != operation {
            return Err(changed().into());
        }
        let cancelled = || ValidationError::Io("Worktree lock recovery was cancelled".into());
        if cancellation.is_cancelled() {
            return Err(cancelled().into());
        }
        let payload = if stale.operation.status == PendingOperationStatus::Applied {
            stale.operation.payload
        } else {
            // The marker is part of the proof that creation succeeded. Save
            // that proof before clearing the marker, even across a crash.
            stale
                .journal
                .persist(store, &stale.operation.payload)
                .map_err(|error| ValidationError::Io(error.to_string()))?
        };
        if !stale.checkout.is_current()
            || !stale.admin.is_current()
            || !named_lease_matches(&stale.lease, &stale.journal)
            || !has_creation_marker(&stale.admin, operation)
        {
            return Err(changed().into());
        }
        if cancellation.is_cancelled() {
            return Err(cancelled().into());
        }
        // The marker is Git's own `locked` file. Unlink it in the pinned
        // administrative directory so a Git child need not take a shared lease.
        fs_safety::unlink_within(&stale.admin, OsStr::new("locked"))
            .map_err(|error| ValidationError::Io(error.to_string()))?;
        if let Some(WorktreeCreationOutcome::Created { worktree, .. }) = &mut stale.journal.outcome
        {
            worktree.lock = WorktreeLock::default();
        }
        // Git is already unlocked. A failed journal update must not report
        // that the marker could not be cleared.
        if let Err(error) = stale.journal.persist(store, &payload) {
            tracing::warn!(%operation, %error, "could not record the recovered worktree lock");
        }
        Ok(())
    }

    fn inspect_worktree_lock(
        &self,
        store: &impl WorktreeOperationStore,
        repository: &Path,
        path: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Result<StaleLock, WorktreeLockStatus>, RepositoryError> {
        use WorktreeLockStatus::{Active, Foreign, Unknown, Unlocked};

        let records = self.list_worktrees(repository, cancellation)?;
        let Some(record) = records.iter().skip(1).find(|record| record.path == path) else {
            return Ok(Err(Unknown));
        };
        if !record.lock.locked {
            return Ok(Err(Unlocked));
        }
        let Some(reason) = record
            .lock
            .reason
            .as_deref()
            .and_then(|r| r.strip_prefix("cagents:"))
        else {
            return Ok(Err(Foreign));
        };
        let Ok(id) = reason.parse::<OperationId>() else {
            return Ok(Err(Unknown));
        };
        if id.to_string() != reason
            || record.bare
            || record.detached
            || record.prunable_reason.is_some()
        {
            return Ok(Err(Unknown));
        }
        let common = self.common_dir(repository, cancellation)?;
        let load = || -> Result<Option<(PendingOperation, WorktreeJournal)>, RepositoryError> {
            let operation = store
                .journaled_worktree_operation(id)
                .map_err(|error| ValidationError::Io(error.to_string()))?;
            Ok(operation.and_then(|operation| {
                let journal = WorktreeJournal::decode(&operation)?;
                let recorded_lock_matches = match &journal.outcome {
                    Some(WorktreeCreationOutcome::Created { worktree, .. }) => {
                        worktree.path == path
                            && worktree.branch == record.branch
                            && worktree.lock == record.lock
                    }
                    _ => true,
                };
                (recorded_lock_matches
                    && operation.id == id
                    && journal.common_dir == common
                    && journal.request.destination == path
                    && record.branch.as_deref() == Some(journal.request.branch.full_ref().as_str())
                    && journal.effects_started
                    && journal.base_oid.is_some()
                    && operation.status != PendingOperationStatus::RolledBack)
                    .then_some((operation, journal))
            }))
        };
        let Some((_, initial)) = load()? else {
            return Ok(Err(Unknown));
        };
        let Ok(file) = open_worktree_lease(&initial.lease_path, false) else {
            return Ok(Err(Unknown));
        };
        if !named_lease_matches(&file, &initial) {
            return Ok(Err(Unknown));
        }
        let lease = match lock_worktree_lease(file, Duration::ZERO) {
            Ok(lease) => lease,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(Err(Active)),
            Err(_) => return Ok(Err(Unknown)),
        };
        // Running is durable before effects, and changes to ReconcileRequired
        // before the creator releases its lease. That intermediate state may
        // still have its original finalizer, so leave it to normal reconciliation.
        // A Running row read before taking the lock cannot prove this.
        let Some((operation, mut journal)) = load()? else {
            return Ok(Err(Unknown));
        };
        if !named_lease_matches(&lease, &journal)
            || journal.state == WorktreeOperationState::ReconcileRequired
        {
            return Ok(Err(Unknown));
        }
        let Ok(checkout) = fs_safety::Root::open(path) else {
            return Ok(Err(Unknown));
        };
        let Some(admin_path) = self.registered_worktree_admin_dir(&journal, cancellation) else {
            return Ok(Err(Unknown));
        };
        let Ok(admin) = fs_safety::Root::open(&admin_path) else {
            return Ok(Err(Unknown));
        };
        if operation.status != PendingOperationStatus::Applied {
            journal.outcome = None;
            self.reconcile_quiescent_worktree_journal(&mut journal);
        }
        if journal.state != WorktreeOperationState::Created
            || journal
                .admin_dir
                .as_ref()
                .is_some_and(|recorded| recorded != &admin_path)
            || !checkout.is_current()
            || !admin.is_current()
            || !has_creation_marker(&admin, id)
        {
            return Ok(Err(Unknown));
        }
        Ok(Ok(StaleLock {
            operation,
            journal,
            lease,
            checkout,
            admin,
        }))
    }
}

fn named_lease_matches(file: &fs::File, journal: &WorktreeJournal) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Some(identity) = journal.lease_identity else {
        return false;
    };
    lease_file_identity(file).ok() == Some(identity)
        && fs::symlink_metadata(&journal.lease_path).is_ok_and(|metadata| {
            metadata.is_file() && (metadata.dev(), metadata.ino()) == identity
        })
}

fn has_creation_marker(admin: &fs_safety::Root, operation: OperationId) -> bool {
    use std::os::unix::fs::MetadataExt;
    let path = Path::new("locked");
    let Ok(mut file) = fs_safety::open_beneath(admin, path) else {
        return false;
    };
    let Ok(opened) = file.metadata() else {
        return false;
    };
    let marker = format!("cagents:{operation}");
    opened.is_file()
        && opened.nlink() == 1
        && fs_safety::read_bounded(&mut file, (marker.len() + 1) as u64)
            .is_ok_and(|bytes| trim_one_line_ending(&bytes) == marker.as_bytes())
        && fs_safety::metadata_beneath(admin, path).is_ok_and(|named| {
            (
                opened.dev(),
                opened.ino(),
                opened.ctime(),
                opened.ctime_nsec(),
            ) == (named.dev(), named.ino(), named.ctime(), named.ctime_nsec())
        })
}
