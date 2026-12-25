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

    /// Lets go of what interrupted checkouts of the pull request from
    /// `head_branch` of `head_repository` still hold in `repository`, so that
    /// it can be checked out again. Answers why one stays as it is, if one
    /// does.
    ///
    /// A creation that made nothing gives its branch and folder back. A
    /// complete worktree loses only the lock that says its creation isn't
    /// over, and is then opened, and moved forward, as any other of the pull
    /// request is. No file in it is touched, and a lock stays unless this app
    /// wrote it and its creator is proved to be gone.
    pub fn release_interrupted_pr_creations(
        &self,
        store: &impl WorktreeOperationStore,
        repository: &Path,
        head_repository: &crate::github::GitHubRepoKey,
        head_branch: &str,
        cancellation: &CancellationToken,
    ) -> Result<Option<String>, RepositoryError> {
        let io_error = |error: &dyn std::fmt::Display| ValidationError::Io(error.to_string());
        let common = self.common_dir(repository, cancellation)?;
        let records = self.list_worktrees(repository, cancellation)?;
        for operation in store
            .journaled_worktree_operations()
            .map_err(|error| io_error(&error))?
        {
            let Some(mut journal) = WorktreeJournal::decode(&operation) else {
                continue;
            };
            if journal.common_dir != common
                || !journal.effects_started
                || !journal.pr_checkout.as_ref().is_some_and(|consent| {
                    consent.head_repository().same_repository(head_repository)
                        && consent.head_branch().as_str() == head_branch
                })
            {
                continue;
            }
            let path = journal.request.destination.clone();
            // One that is being finished settles itself.
            let unresolved = matches!(
                operation.status,
                PendingOperationStatus::Pending | PendingOperationStatus::NeedsReconciliation
            ) && journal.state != WorktreeOperationState::ReconcileRequired;
            if unresolved {
                self.settle_worktree_journal(&mut journal, Duration::ZERO);
                if matches!(
                    journal.state,
                    WorktreeOperationState::Created | WorktreeOperationState::NotCreated
                ) {
                    journal
                        .persist(store, &operation.payload)
                        .map_err(|error| io_error(&error))?;
                }
            }
            let branch = journal.request.branch.full_ref();
            // Settling says what is there only once it had the lease, so
            // nothing is making that folder any more.
            if let Some(WorktreeCreationOutcome::OutcomeUnknown { residual, .. }) = &journal.outcome
                && journal.base_oid.is_some()
                && residual.registered_worktree.is_none()
                && residual.destination != DestinationResidualState::Absent
                && !records.iter().any(|record| {
                    record.path == path || record.branch.as_deref() == Some(branch.as_str())
                })
            {
                return Ok(Some(format!(
                    "The folder {} is where an interrupted checkout was making its worktree, but Git \
                     doesn't know it as one, so it was kept. Move it elsewhere, or delete it if you \
                     need nothing in it, then check the pull request out again.",
                    path.display()
                )));
            }
            let marker = format!("cagents:{}", operation.id);
            if !records.iter().any(|record| {
                record.path == path && record.lock.reason.as_deref() == Some(marker.as_str())
            }) {
                continue;
            }
            match self.classify_worktree_lock(store, repository, &path, cancellation)? {
                WorktreeLockStatus::Stale(id) => {
                    self.unlock_stale_worktree(store, repository, &path, id, cancellation)?;
                }
                WorktreeLockStatus::Active => {
                    return Ok(Some(format!(
                        "The worktree at {} is still being created. Check the pull request out \
                         again once that is over.",
                        path.display()
                    )));
                }
                _ if unresolved => {
                    let kept = self.hand_over_interrupted_worktree(
                        store,
                        repository,
                        &path,
                        cancellation,
                    )?;
                    if kept.is_some() {
                        return Ok(kept);
                    }
                }
                _ => {}
            }
        }
        Ok(None)
    }

    /// Takes the lock off a complete worktree whose creation was interrupted,
    /// and records that creation as over. Answers why it stays, if it does.
    fn hand_over_interrupted_worktree(
        &self,
        store: &impl WorktreeOperationStore,
        repository: &Path,
        path: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Option<String>, RepositoryError> {
        let place = path.display();
        let unfinished = || {
            format!(
                "An interrupted checkout left the worktree at {place} unfinished, so it was kept \
                 as it is. Take anything you need from it, then run \"git worktree remove --force \
                 --force\" with that folder in a terminal and check the pull request out again."
            )
        };
        let gone = matches!(
            fs::symlink_metadata(path),
            Err(error) if error.kind() == io::ErrorKind::NotFound
        );
        let mut lock = match self.abandoned_worktree_lock(store, repository, path, cancellation)? {
            Ok(lock) => lock,
            Err(_) if gone => {
                return Ok(Some(format!(
                    "The worktree that an interrupted checkout made at {place} is gone, but Git \
                     still keeps it locked. If you moved that folder, move it back. If you deleted \
                     it, run \"git worktree remove --force --force\" with that folder in a \
                     terminal. Then check the pull request out again."
                )));
            }
            Err(_) => {
                return Ok(Some(format!(
                    "An interrupted checkout left the worktree at {place} locked, and it isn't \
                     certain that nothing works on it any more, so it was kept as it is. If \
                     nothing does, run \"git worktree unlock\" with that folder in a terminal and \
                     check the pull request out again."
                )));
            }
        };
        // Git writes the files first and then moves the index into place.
        let state = |name: &str| fs::symlink_metadata(lock.admin.path().join(name));
        if !state("index").is_ok_and(|metadata| metadata.is_file())
            || !matches!(
                state("index.lock"),
                Err(error) if error.kind() == io::ErrorKind::NotFound
            )
        {
            return Ok(Some(unfinished()));
        }
        // Moving the branch forward in one of two would leave the other
        // showing the difference as its own changes.
        let reference = lock.journal.request.branch.full_ref();
        if let Some(other) = self
            .list_worktrees(repository, cancellation)?
            .into_iter()
            .find(|other| other.path != path && other.branch.as_deref() == Some(reference.as_str()))
        {
            return Ok(Some(format!(
                "The branch {} is checked out both at {} and, by a checkout that was interrupted, \
                 at {place}. Both were kept. Take anything you need from the second, then run \
                 \"git worktree remove --force --force\" with that folder in a terminal.",
                lock.journal.request.branch.as_str(),
                other.path.display()
            )));
        }
        if let Some(consent) = &lock.journal.pr_checkout
            && consent.tracks_remote()
            && let Err(error) = self
                .reviewed_pr_creation_endpoint(&lock.journal.request, consent, cancellation)
                .and_then(|_| Ok(self.set_upstream_command(&lock.journal.request)?))
                .and_then(|command| Ok(self.run_checked(&command, cancellation)?))
        {
            // Opening the worktree offers to set it, or says what is wrong.
            tracing::warn!(worktree = %place, %error, "could not set the upstream of an interrupted checkout");
        }
        let id = lock.operation.id;
        if cancellation.is_cancelled()
            || !lock.checkout.is_current()
            || !lock.admin.is_current()
            || !named_lease_matches(&lock.lease, &lock.journal)
            || !has_creation_marker(&lock.admin, id)
        {
            return Ok(Some(format!(
                "The worktree at {place} changed meanwhile, so it was kept as it is. Check the \
                 pull request out again."
            )));
        }
        fs_safety::unlink_within(&lock.admin, OsStr::new("locked"))
            .map_err(|error| ValidationError::Io(error.to_string()))?;
        lock.journal.state = WorktreeOperationState::NotCreated;
        lock.journal.detail = format!(
            "It was interrupted before it was finished. Its worktree is still at {place}, for you \
             to open or delete."
        );
        lock.journal.outcome = Some(WorktreeCreationOutcome::NotCreated {
            failure: process_failure(
                &CommandSpec::new(&self.git),
                ProcessFailureKind::Io,
                &lock.journal.detail,
                true,
            ),
        });
        // The worktree is free either way. Only creating another one with the
        // same branch and folder would still find them taken.
        if let Err(error) = lock.journal.persist(store, &lock.operation.payload) {
            tracing::warn!(operation = %id, %error, "could not record an interrupted checkout as over");
        }
        Ok(None)
    }

    /// The lock of a creation that is proved to be over, whose worktree is as
    /// it was made.
    fn inspect_worktree_lock(
        &self,
        store: &impl WorktreeOperationStore,
        repository: &Path,
        path: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Result<StaleLock, WorktreeLockStatus>, RepositoryError> {
        let mut stale = match self.abandoned_worktree_lock(store, repository, path, cancellation)? {
            Ok(stale) => stale,
            Err(status) => return Ok(Err(status)),
        };
        if stale.operation.status != PendingOperationStatus::Applied {
            stale.journal.outcome = None;
            self.reconcile_quiescent_worktree_journal(&mut stale.journal);
        }
        if stale.journal.state != WorktreeOperationState::Created
            || stale
                .journal
                .admin_dir
                .as_deref()
                .is_some_and(|recorded| recorded != stale.admin.path())
            || !stale.checkout.is_current()
            || !stale.admin.is_current()
            || !has_creation_marker(&stale.admin, stale.operation.id)
        {
            return Ok(Err(WorktreeLockStatus::Unknown));
        }
        Ok(Ok(stale))
    }

    /// The lock this app's creation of the worktree at `path` left, holding
    /// the lease that proves its creator and every Git it started to be gone.
    /// Says nothing about how far that creation got.
    fn abandoned_worktree_lock(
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
        let Some((operation, journal)) = load()? else {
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
    let (Some(recorded), Ok(identity)) = (journal.lease_identity, lease_file_identity(file)) else {
        return false;
    };
    is_recorded_lease(file, recorded)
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
