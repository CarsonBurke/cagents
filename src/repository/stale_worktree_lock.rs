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

/// The first few of `paths`, and how many more there are.
fn named(paths: impl ExactSizeIterator<Item = impl Into<String>>) -> String {
    const SHOWN: usize = 3;
    let more = paths.len().saturating_sub(SHOWN);
    let shown = paths
        .take(SHOWN)
        .map(Into::into)
        .collect::<Vec<String>>()
        .join(", ");
    if more == 0 {
        shown
    } else {
        format!("{shown} and {more} more")
    }
}

/// The files and folders for which Git refused to update a worktree. It lists
/// each on a line of its own, after a tab.
fn in_the_way(failure: &ProcessFailure) -> Vec<String> {
    failure
        .stderr
        .split(|byte| *byte == b'\n')
        .filter_map(|line| line.strip_prefix(b"\t"))
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .collect()
}

/// A file that differs between two commits, with its mode and object in each
/// that has it.
struct UpdatedFile {
    path: RepoPath,
    old: Option<(u32, String)>,
    new: Option<(u32, String)>,
}

/// Reads `git diff-tree -z --raw`: `:<modes> <objects> <status>` and a path.
fn parse_updated_files(output: &[u8]) -> Option<Vec<UpdatedFile>> {
    let mut fields = output.split(|byte| *byte == 0);
    let mut files = Vec::new();
    while let (Some(entry), Some(path)) = (fields.next(), fields.next()) {
        let mut columns = std::str::from_utf8(entry)
            .ok()?
            .strip_prefix(':')?
            .split(' ');
        let mut mode = || u32::from_str_radix(columns.next()?, 8).ok();
        let modes = (mode()?, mode()?);
        let mut oid = || columns.next().filter(|oid| is_hex_oid(oid));
        let oids = (oid()?, oid()?);
        let side = |mode: u32, oid: &str| (mode != 0).then(|| (mode, oid.to_owned()));
        files.push(UpdatedFile {
            path: RepoPath::from_bytes(path).ok()?,
            old: side(modes.0, oids.0),
            new: side(modes.1, oids.1),
        });
    }
    Some(files)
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
                self.settle_worktree_journal(
                    &mut journal,
                    Some(operation.created_at_unix_ms),
                    Duration::ZERO,
                );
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
                _ if operation.status == PendingOperationStatus::RolledBack => {
                    let kept = self.finish_handed_over_worktree_unlock(
                        repository,
                        &operation,
                        &journal,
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
        let listed = self.list_checkouts(repository, cancellation)?;
        if let Some(other) = listed
            .iter()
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
        // Git that was told to stop while it moved the branch forward leaves
        // the files it had already written, and no lock on the index.
        if let (Some(from), Some(to)) = (&lock.journal.existing_branch_oid, &lock.journal.base_oid)
            && from != to
            && listed
                .iter()
                .any(|record| record.path == path && record.head_oid.as_ref() == Some(from))
            && let Some(kept) = self.finish_interrupted_update(&lock, from, to, cancellation)?
        {
            return Ok(Some(kept));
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
        // Whoever looked at this creation meanwhile noted that it still ran.
        // Nobody else can have ended it while its lease is held here.
        let recorded = store
            .journaled_worktree_operation(id)
            .map_err(|error| ValidationError::Io(error.to_string()))?
            .map_or(lock.operation.payload, |operation| operation.payload);
        // Persist the terminal state before clearing Git's `locked` marker so
        // a crash between them cannot leave the creation lease permanently
        // occupied once the marker is gone.
        lock.journal
            .persist(store, &recorded)
            .map_err(|error| ValidationError::Io(error.to_string()))?;
        match fs_safety::unlink_within(&lock.admin, OsStr::new("locked")) {
            Ok(()) => {}
            Err(error) if error.is_not_found() => {}
            Err(error) => return Err(ValidationError::Io(error.to_string()).into()),
        }
        // Remove the operation lease once the marker is gone so a worktree
        // later re-locked by hand is not unlocked automatically.
        remove_handed_over_lease(&lock.journal.lease_path);
        Ok(None)
    }

    /// Finishes removing Git's `locked` marker after a previous handover
    /// persisted `NotCreated`/`RolledBack` and stopped before unlinking the
    /// marker. Requires the original recorded lease file to still exist so a
    /// worktree later re-locked by hand is never unlocked.
    fn finish_handed_over_worktree_unlock(
        &self,
        repository: &Path,
        operation: &PendingOperation,
        journal: &WorktreeJournal,
        cancellation: &CancellationToken,
    ) -> Result<Option<String>, RepositoryError> {
        let path = &journal.request.destination;
        let place = path.display();
        let id = operation.id;
        let marker = format!("cagents:{id}");
        let records = self.list_worktrees(repository, cancellation)?;
        let Some(record) = records.iter().skip(1).find(|record| record.path == *path) else {
            return Ok(None);
        };
        if !record.lock.locked
            || record.lock.reason.as_deref() != Some(marker.as_str())
            || record.bare
            || record.detached
            || record.prunable_reason.is_some()
            || record.branch.as_deref() != Some(journal.request.branch.full_ref().as_str())
            || !journal.effects_started
            || journal.base_oid.is_none()
        {
            return Ok(None);
        }
        let Ok(file) = open_worktree_lease(&journal.lease_path, false) else {
            return Ok(None);
        };
        if !named_lease_matches(&file, journal) {
            return Ok(None);
        }
        let lease = match lock_worktree_lease(file, Duration::ZERO) {
            Ok(lease) => lease,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                return Ok(Some(format!(
                    "The worktree at {place} is still being created. Check the pull request out \
                     again once that is over."
                )));
            }
            Err(_) => return Ok(None),
        };
        let Ok(checkout) = fs_safety::Root::open(path) else {
            return Ok(None);
        };
        let Some(admin_path) = self.registered_worktree_admin_dir(journal, cancellation) else {
            return Ok(None);
        };
        let Ok(admin) = fs_safety::Root::open(&admin_path) else {
            return Ok(None);
        };
        let state = |name: &str| fs::symlink_metadata(admin.path().join(name));
        if !state("index").is_ok_and(|metadata| metadata.is_file())
            || !matches!(
                state("index.lock"),
                Err(error) if error.kind() == io::ErrorKind::NotFound
            )
        {
            return Ok(None);
        }
        if cancellation.is_cancelled()
            || !checkout.is_current()
            || !admin.is_current()
            || !named_lease_matches(&lease, journal)
            || !has_creation_marker(&admin, id)
        {
            return Ok(Some(format!(
                "The worktree at {place} changed meanwhile, so it was kept as it is. Check the \
                 pull request out again."
            )));
        }
        match fs_safety::unlink_within(&admin, OsStr::new("locked")) {
            Ok(()) => {}
            Err(error) if error.is_not_found() => {}
            Err(error) => return Err(ValidationError::Io(error.to_string()).into()),
        }
        remove_handed_over_lease(&journal.lease_path);
        Ok(None)
    }

    /// Finishes moving the branch of an interrupted checkout from commit
    /// `from` to `to` if Git had begun to write the files. Answers why it
    /// can't, if a file that the update changes holds anything but what it has
    /// in one of the two: half of a file and a person's work look the same.
    ///
    /// Only files that are complete in `to` are staged, so Git takes them for
    /// done and itself refuses to replace any that changes meanwhile.
    fn finish_interrupted_update(
        &self,
        lock: &StaleLock,
        from: &str,
        to: &str,
        cancellation: &CancellationToken,
    ) -> Result<Option<String>, RepositoryError> {
        let request = &lock.journal.request;
        let worktree = &request.destination;
        let place = worktree.display();
        let listed = self.run_checked(
            &self
                .git_read(
                    worktree,
                    ["diff-tree", "-r", "-z", "--raw", "--no-renames", from, to],
                )
                .env("GIT_NO_LAZY_FETCH", "1"),
            cancellation,
        )?;
        let files =
            parse_updated_files(&listed.stdout).ok_or_else(|| RepositoryError::InvalidOutput {
                field: "diff-tree",
                reason: "a changed file isn't as Git lists them".into(),
            })?;
        // Where a folder makes way for a file, Git takes that file for
        // somebody's own as long as the old commit is checked out.
        let folders = files
            .iter()
            .filter(|file| file.new.is_none())
            .flat_map(|file| file.path.as_path().ancestors().skip(1))
            .collect::<HashSet<_>>();
        let mut begun = false;
        let mut unknown = Vec::new();
        let mut present = Vec::new();
        for file in &files {
            let path = file.path.as_path();
            match fs::symlink_metadata(worktree.join(path)) {
                Ok(metadata) if metadata.is_dir() => {
                    let submodule = [&file.old, &file.new]
                        .into_iter()
                        .flatten()
                        .any(|(mode, _)| *mode == GITLINK_MODE);
                    if submodule {
                        continue;
                    }
                    if file.new.is_none() || folders.contains(path) {
                        begun |= file.old.is_some();
                    } else {
                        unknown.push(&file.path);
                    }
                }
                Ok(metadata) => present.push((file, metadata)),
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) =>
                {
                    begun |= file.old.is_some();
                }
                Err(_) => unknown.push(&file.path),
            }
        }
        let mut done = Vec::new();
        let contents = self.updated_file_contents(worktree, &present, cancellation)?;
        for ((file, _), content) in present.iter().zip(contents) {
            if content.is_some() && content == file.new && !folders.contains(file.path.as_path()) {
                done.push(file.path.clone());
            } else if content.is_none() || content != file.old {
                unknown.push(&file.path);
            }
        }
        if !unknown.is_empty() {
            let named = named(unknown.iter().map(|path| path.display()));
            return Ok(Some(format!(
                "The checkout at {place} stopped before its files were updated to the pull \
                 request, and it can't be told whether these are part of that or your own changes: \
                 {named}. Everything was kept. Move them out of that folder, then check the \
                 pull request out again."
            )));
        }
        if !begun && done.is_empty() {
            return Ok(None);
        }
        let finished = (|| -> Result<(), RepositoryError> {
            self.refuse_branch_in_use(request, &lock.journal.common_dir, true, cancellation)?;
            if !done.is_empty() {
                let mut stage = self.stage_command(worktree, &done)?.without_timeout();
                stage.inherited_lease = Some(inherited_worktree_lease(&lock.lease)?);
                self.run_checked(&stage, cancellation)?;
            }
            let mut advance = self.advance_command(worktree, to);
            advance.inherited_lease = Some(inherited_worktree_lease(&lock.lease)?);
            self.run_checked(&advance, cancellation)?;
            Ok(())
        })();
        match finished {
            Ok(()) => Ok(None),
            Err(error) if cancellation.is_cancelled() => Err(error),
            Err(RepositoryError::Process(failure)) if !in_the_way(&failure).is_empty() => {
                let named = named(in_the_way(&failure).into_iter());
                Ok(Some(format!(
                    "The checkout at {place} stopped before its files were updated to the pull \
                     request. Finishing that would replace files of yours, also ones that Git \
                     ignores, so everything was kept. They are at, or in: {named}. Move them out \
                     of that folder, then check the pull request out again."
                )))
            }
            Err(error) => Ok(Some(format!(
                "The checkout at {place} stopped before its files were updated to the pull \
                 request, and that couldn't be finished, so everything was kept: {error}"
            ))),
        }
    }

    /// The mode and object that Git would record for each of these files, or
    /// `None` for what it can't be asked about.
    fn updated_file_contents(
        &self,
        worktree: &Path,
        files: &[(&UpdatedFile, fs::Metadata)],
        cancellation: &CancellationToken,
    ) -> Result<Vec<Option<(u32, String)>>, RepositoryError> {
        use std::os::unix::{ffi::OsStrExt, fs::PermissionsExt};

        // Git reads one path a line, and one that begins with a quote as
        // quoted.
        let listable = |file: &UpdatedFile, metadata: &fs::Metadata| {
            let path = file.path.as_bytes();
            metadata.is_file() && !path.contains(&b'\n') && !path.starts_with(b"\"")
        };
        let mut input = Vec::new();
        for (file, _) in files
            .iter()
            .filter(|(file, metadata)| listable(file, metadata))
        {
            input.extend_from_slice(file.path.as_bytes());
            input.push(b'\n');
        }
        let hash = |argument: &str, input: Vec<u8>| -> Result<String, RepositoryError> {
            let command = self
                .git_literal_mutation(worktree, ["hash-object", argument])
                .stdin(input)
                .without_timeout();
            let output = self.run_checked(&command, cancellation)?;
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        };
        let hashed = if input.is_empty() {
            String::new()
        } else {
            hash("--stdin-paths", input)?
        };
        let mut hashed = hashed.lines();
        files
            .iter()
            .map(|(file, metadata)| -> Result<_, RepositoryError> {
                if metadata.is_symlink() {
                    let Ok(target) = fs::read_link(worktree.join(file.path.as_path())) else {
                        return Ok(None);
                    };
                    let oid = hash("--stdin", target.as_os_str().as_bytes().to_vec())?;
                    return Ok(Some((0o120_000, oid.trim_end().to_owned())));
                }
                if !listable(file, metadata) {
                    return Ok(None);
                }
                let executable = metadata.permissions().mode() & 0o100 != 0;
                let mode = if executable { 0o100_755 } else { 0o100_644 };
                Ok(hashed.next().map(|oid| (mode, oid.to_owned())))
            })
            .collect()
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

fn remove_handed_over_lease(lease_path: &Path) {
    match fs::remove_file(lease_path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            tracing::warn!(
                lease = %lease_path.display(),
                %error,
                "could not remove handed-over worktree operation lease"
            );
        }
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
