use super::*;
use crate::worktree_content::SNAPSHOT_REFS;

/// What a creation's journal says until Git's work is looked at.
const GIT_FINISHED: &str = "Git finished";

/// How the warning ends that the base couldn't be fetched, which stops no
/// creation. A journal has nothing else to tell it by.
const FROM_CACHE: &str = ", so this starts from the copy fetched earlier";
/// The same in the journals of earlier versions.
const FROM_CACHE_BEFORE: &str = "; created from its last fetched commit";

/// These states map to the generic journal: Prepared/Running => Pending,
/// Created => Applied, NotCreated => RolledBack, all unresolved recovery
/// states => NeedsReconciliation. Unknown never releases the identity lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeOperationState {
    Prepared,
    Running,
    ReconcileRequired,
    Created,
    NotCreated,
    OutcomeUnknown,
    MalformedPayload,
    JournalWriteFailed,
    LeaseConflict,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum WorktreeProgressStage {
    Validating,
    ResolvingBase,
    RunningGit,
    Reconciling,
    Finished,
}

#[derive(Debug, Clone)]
pub struct WorktreeProgressEvent {
    pub operation_id: OperationId,
    pub generation: u64,
    pub stage: WorktreeProgressStage,
}

/// Where a creation says how far it got. Reporting never holds it up.
pub trait WorktreeProgress {
    fn report(&self, event: WorktreeProgressEvent);
}

/// A creation nobody follows.
impl WorktreeProgress for () {
    fn report(&self, _event: WorktreeProgressEvent) {}
}

/// A creation emits at most five events, so a bounded(8) channel of its own
/// cannot drop a stage.
#[cfg(feature = "ui")]
impl WorktreeProgress for async_channel::Sender<WorktreeProgressEvent> {
    fn report(&self, event: WorktreeProgressEvent) {
        let _ = self.try_send(event);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeOperationReport {
    pub operation_id: OperationId,
    pub generation: u64,
    pub request: Option<CreateWorktreeRequest>,
    pub state: WorktreeOperationState,
    pub outcome: Option<WorktreeCreationOutcome>,
    pub detail: String,
    pub created_at_unix_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct WorktreeJournal {
    pub(super) version: u32,
    pub(super) request: CreateWorktreeRequest,
    pub(super) common_dir: PathBuf,
    pub(super) generation: u64,
    pub(super) state: WorktreeOperationState,
    // Held across every filesystem/Git effect and inherited by child processes.
    // Unlike a pid, the kernel lease cannot be confused by pid reuse or reboot.
    pub(super) lease_path: PathBuf,
    pub(super) lease_identity: Option<(u64, u64)>,
    pub(super) effects_started: bool,
    pub(super) checkout_completed: bool,
    pub(super) base_oid: Option<String>,
    #[serde(default)]
    pub(super) existing_branch_oid: Option<String>,
    /// Exact PR consent is durable before fetching. Ordinary payloads stay unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) pr_checkout: Option<PrWorktreeCreationConsent>,
    /// The administrative directory Git keeps for the created worktree,
    /// `<common dir>/worktrees/<name>`. Unlike its path, it stays with the
    /// worktree when the worktree is moved, and no two live worktrees share
    /// one. Absent until the worktree is known to be created, and in
    /// journals written before it was recorded.
    #[serde(default)]
    pub(super) admin_dir: Option<PathBuf>,
    pub(super) outcome: Option<WorktreeCreationOutcome>,
    pub(super) warnings: Vec<ProcessFailure>,
    pub(super) detail: String,
}

fn operation_timestamp() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or_default()
}

/// A managed destination lies strictly inside the managed root. A branch with
/// slashes nests its directory under intermediate ones, so the destination
/// need not be the root's direct child, but it can never be the root itself
/// or leave it.
pub(super) fn destination_within_managed_root(destination: &Path, managed_root: &Path) -> bool {
    destination != managed_root && destination.starts_with(managed_root)
}

pub(super) fn journal_identity(common: &Path, request: &CreateWorktreeRequest) -> String {
    use std::os::unix::ffi::OsStrExt;
    // Length-delimited raw path bytes avoid aliases from lossy UTF-8 or separators.
    serde_json::to_string(&(
        common.as_os_str().as_bytes(),
        request.branch.as_str(),
        request.destination.as_os_str().as_bytes(),
    ))
    .expect("byte slices and strings serialize")
}

pub use crate::worktree_cleanup::RemovedWorktree;

/// The worktree Git still has registered at `destination` although its folder
/// is gone, found by the administrative directory whose `gitdir` names it.
fn missing_registration_at(common_dir: &Path, destination: &Path) -> Option<RemovedWorktree> {
    if !matches!(fs::symlink_metadata(destination), Err(error) if error.kind() == io::ErrorKind::NotFound)
    {
        return None;
    }
    let named = destination.join(".git");
    let admin_dir = fs::read_dir(common_dir.join("worktrees"))
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|admin| {
            fs::read_to_string(admin.join("gitdir"))
                .is_ok_and(|line| Path::new(line.trim_end()) == named)
        })?;
    let branch = fs::read_to_string(admin_dir.join("HEAD"))
        .ok()
        .and_then(|head| head.trim_end().strip_prefix("ref: ").map(str::to_owned));
    Some(RemovedWorktree {
        common_dir: common_dir.to_path_buf(),
        admin_dir: fs::canonicalize(&admin_dir).ok()?,
        path: destination.to_path_buf(),
        branch,
    })
}

/// Releases the identities held by the applied creations of `removed`.
///
/// An applied creation keeps its identity so that a replay of the request
/// cannot run while what it made exists. Once the user has deleted the
/// worktree there is nothing left to protect, and holding on would refuse
/// creating the same worktree again for good (#269).
///
/// A creation is known to have made `removed` by the administrative
/// directory it recorded, which follows the worktree wherever it was moved
/// and is never shared by two live worktrees, so a creation whose worktree
/// still exists is never released. A creation recorded before that directory
/// was must have been made at the removed path on the branch the removed
/// worktree had checked out; Git refuses checking a branch out twice, so its
/// worktree cannot be live elsewhere on that branch. A worktree removed any
/// other way is found gone once it is asked for again; see
/// `RepositoryService::replaced_worktree_creations`.
///
/// Every matching creation is attempted; the failures are returned.
pub fn release_deleted_worktree_creations<S: WorktreeOperationStore>(
    store: &S,
    removed: &RemovedWorktree,
) -> Result<(), Vec<S::Error>> {
    let mut failures = Vec::new();
    let creations = applied_worktree_creations(store, |journal| journal.created(removed))
        .map_err(|error| vec![error])?;
    for operation in creations {
        if let Err(error) = store.release_worktree_creation(operation.id) {
            failures.push(error);
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures)
    }
}

fn applied_worktree_creations<S: WorktreeOperationStore>(
    store: &S,
    wanted: impl Fn(&WorktreeJournal) -> bool,
) -> Result<Vec<PendingOperation>, S::Error> {
    Ok(store
        .journaled_worktree_operations()?
        .into_iter()
        .filter(|operation| {
            operation.status == PendingOperationStatus::Applied
                && WorktreeJournal::deserialize(&operation.payload)
                    .is_ok_and(|journal| wanted(&journal))
        })
        .collect())
}

// Configured roots may intentionally be siblings (../worktrees). Resolve
// symlinks before each parent step, then hand the journal an absolute path
// without traversal components. Explicit destinations keep the strict guard.
pub(super) fn canonical_managed_directory(path: &Path) -> io::Result<PathBuf> {
    let mut resolved = PathBuf::new();
    for component in path.components() {
        if component == std::path::Component::ParentDir {
            resolved = canonical_future_path(&resolved)?;
            resolved.pop();
        } else {
            resolved.push(component.as_os_str());
        }
    }
    canonical_future_path(&resolved)
}

pub(super) fn canonical_future_path(path: &Path) -> io::Result<PathBuf> {
    use std::path::Component;
    if !path.is_absolute()
        || path
            .components()
            .any(|part| matches!(part, Component::ParentDir))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path must be absolute without parent traversal",
        ));
    }
    match fs::canonicalize(path) {
        Ok(path) => Ok(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let parent = path.parent().ok_or(error)?;
            let name = path
                .file_name()
                .ok_or_else(|| io::Error::other("missing path name"))?;
            Ok(canonical_future_path(parent)?.join(name))
        }
        Err(error) => Err(error),
    }
}

pub(super) fn worktree_lease(path: &Path, create: bool) -> io::Result<crate::instance::OwnedLock> {
    worktree_lease_with_grace(path, create, Duration::ZERO)
}

fn worktree_lease_with_grace(
    path: &Path,
    create: bool,
    grace: Duration,
) -> io::Result<crate::instance::OwnedLock> {
    lock_worktree_lease(open_worktree_lease(path, create)?, grace)
}

pub(super) fn open_worktree_lease(path: &Path, create: bool) -> io::Result<fs::File> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    // SAFETY: geteuid has no preconditions.
    if !metadata.is_file()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.nlink() != 1
        || metadata.mode() & 0o077 != 0
    {
        return Err(io::Error::other("unsafe worktree operation lease file"));
    }
    Ok(file)
}

pub(super) fn lock_worktree_lease(
    file: fs::File,
    grace: Duration,
) -> io::Result<crate::instance::OwnedLock> {
    let deadline = Instant::now() + grace;
    loop {
        match crate::instance::owned_file_lock(file.try_clone()?, libc::LOCK_EX | libc::LOCK_NB) {
            Ok(guard) => return Ok(guard),
            Err(error) => {
                if error.kind() != io::ErrorKind::WouldBlock || Instant::now() >= deadline {
                    return Err(error);
                }
                // Only a live owner or independently locked child now contends.
                thread::sleep(
                    Duration::from_millis(2)
                        .min(deadline.saturating_duration_since(Instant::now())),
                );
            }
        }
    }
}

/// Whether the Git that checks the worktree out ended by itself: it finished
/// or, as when a hook of it fails, reported a failure. Only the last warning
/// of an attempt that is recorded as over tells the latter, as earlier ones
/// may come from the remote.
pub(super) fn git_is_over(journal: &WorktreeJournal) -> bool {
    journal.checkout_completed
        || match journal.state {
            WorktreeOperationState::Created => true,
            WorktreeOperationState::ReconcileRequired => journal
                .warnings
                .last()
                .is_some_and(|failure| failure.kind == ProcessFailureKind::Exit),
            _ => false,
        }
}

/// The lease of a creation to settle, and whether nothing else holds it.
///
/// What a hook leaves running in the background keeps a share of it for as
/// long as it runs. Once Git is known to be over, that is no reason to wait,
/// and a share beside it will do. An owner that hasn't started Git yet holds
/// the lease alone, and refuses either.
fn settlement_lease(
    journal: &WorktreeJournal,
    grace: Duration,
) -> io::Result<(crate::instance::OwnedLock, bool)> {
    match worktree_lease_with_grace(&journal.lease_path, false, grace) {
        Err(error) if error.kind() == io::ErrorKind::WouldBlock && git_is_over(journal) => {
            let lease = open_worktree_lease(&journal.lease_path, false)?;
            let shared = crate::instance::owned_file_lock(lease, libc::LOCK_SH | libc::LOCK_NB)?;
            Ok((shared, false))
        }
        lease => lease.map(|lease| (lease, true)),
    }
}

/// Prepare a child handoff while retaining the parent's scoped ownership.
/// Settlement always requests EX, so SH still fences it. The process opens its
/// independent SH description only after fork: unrelated parent forks can copy
/// this guard, but cannot inherit an intended child's independent lock.
pub(super) fn inherited_worktree_lease(lease: &fs::File) -> Result<i32, RepositoryError> {
    // flock conversion is not atomic. On contention the caller must abort the
    // operation before executing another command, even if EX was lost.
    if unsafe { libc::flock(lease.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } != 0 {
        return Err(ValidationError::Io(format!(
            "cannot prepare child lease: {}",
            io::Error::last_os_error()
        ))
        .into());
    }
    Ok(lease.as_raw_fd())
}

/// How long `git worktree add` that is told to stop may take to remove the
/// folder it began, which Git does itself. No other command here has one.
const CHECKOUT_CLEANUP: Duration = Duration::from_secs(10);

/// A checkout takes as long as its files, filters and hooks do: whoever asked
/// for the worktree can cancel it. It is over when Git is, not when what a
/// hook left running in the background is.
fn checking_out(command: CommandSpec) -> CommandSpec {
    command.without_timeout().keep_output_ends()
}

/// Whether Git holds the lock on `branch`, or left it behind. It is evidence,
/// never debris this service is entitled to remove: the daemon removes those
/// from before the computer started. No other lock in the repository says
/// anything about this creation, whose own Git the operation lease has proved
/// to be over.
fn branch_locked(common: &Path, branch: &ValidatedBranchName) -> bool {
    let mut lock = common.join(branch.full_ref()).into_os_string();
    lock.push(".lock");
    !matches!(
        fs::symlink_metadata(lock),
        Err(error) if matches!(
            error.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
        )
    )
}

impl WorktreeJournal {
    /// Validates a row before its payload can be used as ownership evidence.
    pub(super) fn decode(operation: &PendingOperation) -> Option<Self> {
        let journal = Self::deserialize(&operation.payload).ok()?;
        let status_matches = match operation.status {
            PendingOperationStatus::Applied => {
                journal.state == WorktreeOperationState::Created
                    && matches!(
                        journal.outcome,
                        Some(WorktreeCreationOutcome::Created { .. })
                    )
            }
            PendingOperationStatus::RolledBack => {
                journal.state == WorktreeOperationState::NotCreated
                    && matches!(
                        journal.outcome,
                        Some(WorktreeCreationOutcome::NotCreated { .. })
                    )
            }
            _ => matches!(
                journal.state,
                WorktreeOperationState::Prepared
                    | WorktreeOperationState::Running
                    | WorktreeOperationState::ReconcileRequired
                    | WorktreeOperationState::OutcomeUnknown
            ),
        };
        let valid_paths = [
            &journal.common_dir,
            &journal.request.managed_root,
            &journal.request.destination,
        ]
        .iter()
        .all(|path| {
            path.is_absolute()
                && !path
                    .components()
                    .any(|part| matches!(part, std::path::Component::ParentDir))
        });
        let valid = journal.version == 1
            && operation.entity_kind == "worktree_creation"
            && operation.action == "create"
            && status_matches
            && valid_paths
            && journal.request.operation_id == operation.id
            && journal.generation == operation.base_generation
            && operation.entity_id == journal_identity(&journal.common_dir, &journal.request)
            && journal.lease_path == journal.common_dir.join(format!("cagents-operation-{}.lease", operation.id))
            && destination_within_managed_root(&journal.request.destination, &journal.request.managed_root)
            // Fetch can start before the checkout target is resolved.
            && journal.base_oid.as_ref().is_none_or(|oid| is_hex_oid(oid))
            && journal.existing_branch_oid.as_ref().is_none_or(|oid| is_hex_oid(oid))
            && (!journal.checkout_completed || (journal.effects_started && journal.base_oid.is_some()))
            && ValidatedBranchName::parse(journal.request.branch.as_str()).is_ok()
            && journal.request.base.validate().is_ok()
            && journal.valid_pr_checkout_evidence();
        valid.then_some(journal)
    }

    /// Whether this creation made `removed`; see
    /// [`release_deleted_worktree_creations`].
    pub(super) fn created(&self, removed: &RemovedWorktree) -> bool {
        if self.common_dir != removed.common_dir {
            return false;
        }
        match &self.admin_dir {
            Some(admin_dir) => *admin_dir == removed.admin_dir,
            None => {
                self.request.destination == removed.path
                    && removed.branch.as_deref() == Some(self.request.branch.full_ref().as_str())
            }
        }
    }

    pub(super) fn report(&self, created_at_unix_ms: i64) -> WorktreeOperationReport {
        let mut outcome = self.outcome.clone();
        // A worktree this operation created must never be reported without
        // its creation time. The record carries the destination's filesystem
        // birth time, which several filesystems - overlay and network mounts
        // among them - do not keep, and a caller that orders worktrees by
        // creation can only put a timeless row last. This journal already
        // holds the instant the operation began, which is the creation
        // instant to within the seconds Git spent on it, so fill the gap from
        // the record this operation owns rather than by re-stating a
        // filesystem that has already answered.
        if let Some(WorktreeCreationOutcome::Created { worktree, .. }) = &mut outcome {
            worktree
                .created_at_unix_ms
                .get_or_insert(created_at_unix_ms);
        }
        WorktreeOperationReport {
            operation_id: self.request.operation_id,
            generation: self.generation,
            request: Some(self.request.clone()),
            state: self.state,
            outcome,
            detail: self.detail.clone(),
            created_at_unix_ms,
        }
    }

    pub(super) fn persist<S: WorktreeOperationStore>(
        &self,
        store: &S,
        prior: &serde_json::Value,
    ) -> Result<serde_json::Value, S::Error> {
        let payload = serde_json::to_value(self)?;
        let status = match self.state {
            WorktreeOperationState::Prepared | WorktreeOperationState::Running => {
                PendingOperationStatus::Pending
            }
            WorktreeOperationState::Created => PendingOperationStatus::Applied,
            WorktreeOperationState::NotCreated => PendingOperationStatus::RolledBack,
            _ => PendingOperationStatus::NeedsReconciliation,
        };
        store.update_operation(self.request.operation_id, prior, &payload, status)?;
        Ok(payload)
    }
}

impl<E: ProcessExecutor> RepositoryService<E> {
    /// Resolve only the currently authorized invocation's checkout. Callers
    /// still bind its physical marker to retained metadata before using it.
    pub fn invocation_worktree(
        &self,
        repository: &Path,
        cancellation: &CancellationToken,
    ) -> Result<PathBuf, RepositoryError> {
        let command = self.worktree_root_command(repository);
        let output = self.run_checked(&command, cancellation)?;
        attach_repository_process(parse_path_line(&output.stdout, "worktree_root"), &output)
    }

    /// A separate primary Git directory has no portable checkout backlink.
    /// Read its explicit common-local worktree setting through this service's
    /// existing executor; a linked-worktree invocation must not rediscover or
    /// grant command authority to a foreign checkout just to resolve it.
    pub fn configured_primary_worktree(
        &self,
        repository: &Path,
        cancellation: &CancellationToken,
    ) -> Result<PathBuf, RepositoryError> {
        let command = self.git_read(
            repository,
            ["config", "--local", "--path", "--get", "core.worktree"],
        );
        let output = self.run_checked(&command, cancellation)?;
        attach_repository_process(parse_path_line(&output.stdout, "primary_worktree"), &output)
    }

    /// Classifies the repository's `extensions.refStorage` backend.
    pub fn ref_storage(
        &self,
        repository: &Path,
        cancellation: &CancellationToken,
    ) -> Result<RefStorage, RepositoryError> {
        let command = self.git_read(
            repository,
            ["config", "--local", "--get", "extensions.refStorage"],
        );
        let output = self.run(&command, cancellation)?;
        if output.exit_code == Some(1) {
            return Ok(RefStorage::Files);
        }
        if output.success {
            return Ok(RefStorage::from_config_value(Some(&output.stdout)));
        }
        Err(git_failure(&command, output).into())
    }

    /// Checks that the repository uses Git's loose and packed files backend.
    pub fn uses_files_ref_storage(
        &self,
        repository: &Path,
        cancellation: &CancellationToken,
    ) -> Result<bool, RepositoryError> {
        Ok(self.ref_storage(repository, cancellation)? == RefStorage::Files)
    }

    /// The canonical common directory of `repository`, the one a creation
    /// journal records and its identity is keyed by.
    pub fn common_dir(
        &self,
        repository: &Path,
        cancellation: &CancellationToken,
    ) -> Result<PathBuf, RepositoryError> {
        let output = self.run_checked(
            &self.git_read(
                repository,
                ["rev-parse", "--path-format=absolute", "--git-common-dir"],
            ),
            cancellation,
        )?;
        Ok(
            fs::canonicalize(parse_path_line(&output.stdout, "common_dir")?)
                .map_err(|e| ValidationError::Io(e.to_string()))?,
        )
    }

    /// The canonical Git directory of `worktree`: for a linked worktree, the
    /// administrative directory Git keeps for it in the common directory.
    pub fn git_dir(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<PathBuf, RepositoryError> {
        let output = self.run_checked(
            &self.git_read(
                worktree,
                ["rev-parse", "--path-format=absolute", "--git-dir"],
            ),
            cancellation,
        )?;
        Ok(
            fs::canonicalize(parse_path_line(&output.stdout, "git_dir")?)
                .map_err(|e| ValidationError::Io(e.to_string()))?,
        )
    }

    /// The production entrypoint. No caller may create the managed root first.
    /// The retained token and generation belong to the caller, which follows
    /// `progress`.
    pub fn create_worktree_journaled(
        &self,
        store: &impl WorktreeOperationStore,
        request: &CreateWorktreeRequest,
        generation: u64,
        cancellation: &CancellationToken,
        progress: &impl WorktreeProgress,
    ) -> WorktreeOperationReport {
        self.create_worktree_journaled_with_pr_consent(
            store,
            request,
            None,
            generation,
            cancellation,
            progress,
        )
    }

    /// Create the reviewed PR commit and source through the ordinary durable
    /// creation, tracking, setup and settlement pipeline.
    pub fn create_worktree_journaled_for_pr(
        &self,
        store: &impl WorktreeOperationStore,
        request: &CreateWorktreeRequest,
        consent: &PrWorktreeCreationConsent,
        generation: u64,
        cancellation: &CancellationToken,
        progress: &impl WorktreeProgress,
    ) -> WorktreeOperationReport {
        self.create_worktree_journaled_with_pr_consent(
            store,
            request,
            Some(consent),
            generation,
            cancellation,
            progress,
        )
    }

    pub(super) fn create_worktree_journaled_with_pr_consent(
        &self,
        store: &impl WorktreeOperationStore,
        request: &CreateWorktreeRequest,
        consent: Option<&PrWorktreeCreationConsent>,
        generation: u64,
        cancellation: &CancellationToken,
        progress: &impl WorktreeProgress,
    ) -> WorktreeOperationReport {
        let created_at = operation_timestamp();
        let emit = |stage| {
            progress.report(WorktreeProgressEvent {
                operation_id: request.operation_id,
                generation,
                stage,
            });
        };
        emit(WorktreeProgressStage::Validating);
        let failure_report = |state, detail: String| WorktreeOperationReport {
            operation_id: request.operation_id,
            generation,
            request: Some(request.clone()),
            state,
            outcome: None,
            detail,
            created_at_unix_ms: created_at,
        };
        let mut journal = match self.prepare_worktree_journal(request, generation, cancellation) {
            Ok(journal) => journal,
            Err(error) => {
                if cancellation.is_cancelled() {
                    // Discovery is read-only and begin_operation has not run:
                    // service control flow proves that no mutation was attempted.
                    emit(WorktreeProgressStage::Reconciling);
                    emit(WorktreeProgressStage::Finished);
                    let mut report = failure_report(
                        WorktreeOperationState::NotCreated,
                        "Cancelled during read-only validation; no mutation was accepted".into(),
                    );
                    report.outcome = Some(WorktreeCreationOutcome::NotCreated {
                        failure: repository_warning(&self.git, error),
                    });
                    return report;
                }
                emit(WorktreeProgressStage::Finished);
                return failure_report(WorktreeOperationState::MalformedPayload, error.to_string());
            }
        };
        if let Some(consent) = consent {
            if let Err(error) = consent.validate_request(&journal.request) {
                emit(WorktreeProgressStage::Finished);
                let detail =
                    format!("PR checkout consent changed: {error}; prepare checkout again");
                let failure = process_failure(
                    &CommandSpec::new(&self.git),
                    ProcessFailureKind::Io,
                    &detail,
                    false,
                );
                let mut report = failure_report(WorktreeOperationState::NotCreated, detail);
                report.outcome = Some(WorktreeCreationOutcome::NotCreated { failure });
                return report;
            }
            journal.pr_checkout = Some(consent.clone());
        }
        // Before anything is journaled: admission lets go of the creation that
        // made the missing worktree, and reconciling would take its record for
        // this creation's own. It is asked again right before Git.
        if journal.request.replaces_missing
            && let Err(error) = self.replaced_worktree(&journal, cancellation)
        {
            emit(WorktreeProgressStage::Finished);
            let mut report = failure_report(WorktreeOperationState::NotCreated, error.to_string());
            report.outcome = Some(WorktreeCreationOutcome::NotCreated {
                failure: repository_warning(&self.git, error),
            });
            return report;
        }
        let mut payload = match serde_json::to_value(&journal) {
            Ok(payload) => payload,
            Err(error) => {
                return failure_report(WorktreeOperationState::MalformedPayload, error.to_string());
            }
        };
        let operation = PendingOperation {
            id: request.operation_id,
            entity_kind: "worktree_creation".into(),
            entity_id: journal_identity(&journal.common_dir, &journal.request),
            action: "create".into(),
            base_generation: generation,
            payload: payload.clone(),
            status: PendingOperationStatus::Pending,
            created_at_unix_ms: created_at,
            updated_at_unix_ms: created_at,
        };
        // Re-settle any prior OutcomeUnknown row for this identity before
        // taking the lease: if the user already cleaned up what it left behind,
        // the retry can proceed immediately without restarting.
        let admission = self
            .settle_conflicting_worktree_creations(store, &operation)
            .and_then(|()| self.replaced_worktree_creations(store, &journal, cancellation))
            .and_then(|creations| {
                store.begin_operation_replacing_worktree_creations(&operation, &creations)
            });
        if let Err(error) = admission {
            emit(WorktreeProgressStage::Finished);
            return if error.to_string().contains("lease is occupied") {
                failure_report(
                    WorktreeOperationState::LeaseConflict,
                    "An earlier creation of the same worktree hasn't ended".into(),
                )
            } else {
                failure_report(
                    WorktreeOperationState::JournalWriteFailed,
                    record_unsaved(error),
                )
            };
        }
        // From this commit onward every effect is recoverable through this row.
        let lease = match worktree_lease(&journal.lease_path, true) {
            Ok(lease) => lease,
            Err(error) => {
                journal.state = WorktreeOperationState::OutcomeUnknown;
                journal.detail = format!("cagents couldn't mark it as under way: {error}");
                return finish_worktree_journal(store, &journal, &payload, created_at, &emit);
            }
        };
        if let Err(error) = record_boot(&lease) {
            // Only settling this creation after a restart may need it.
            tracing::warn!(%error, "could not note when a worktree creation began");
        }
        journal.lease_identity = match lease_file_identity(&lease) {
            Ok(identity) => Some(identity),
            Err(error) => {
                emit(WorktreeProgressStage::Finished);
                return failure_report(
                    WorktreeOperationState::JournalWriteFailed,
                    error.to_string(),
                );
            }
        };
        journal.state = WorktreeOperationState::Running;
        if let Err(error) = journal.persist(store, &payload).map(|next| payload = next) {
            emit(WorktreeProgressStage::Finished);
            return failure_report(
                WorktreeOperationState::JournalWriteFailed,
                record_unsaved(error),
            );
        }
        emit(WorktreeProgressStage::ResolvingBase);
        let mut journal_write_failed = false;
        let mut warned = None;
        let mut replaced = None;
        let attempt = (|| -> Result<(), RepositoryError> {
            if cancellation.is_cancelled() {
                return Err(process_failure(
                    &CommandSpec::new(&self.git),
                    ProcessFailureKind::Cancelled,
                    "termination requested before Git",
                    false,
                )
                .into());
            }
            if let Some(consent) = &journal.pr_checkout
                && let Some(existing) = &journal.existing_branch_oid
            {
                self.refuse_branch_past_reviewed_head(
                    &journal.request,
                    consent,
                    existing,
                    cancellation,
                )?;
            }
            // The durable identity lease must win over changed repository state:
            // a replay is still a conflict after an earlier attempt made a branch.
            if journal.existing_branch_oid.is_some()
                && !(matches!(&journal.request.base, BaseRevision::LocalBranch(branch) if branch == &journal.request.branch)
                    || (journal.request.track
                        && matches!(&journal.request.base, BaseRevision::RemoteRef(_)))
                    || journal.pr_checkout.as_ref().is_some_and(|consent| {
                        !consent.tracks_remote()
                            && matches!(&journal.request.base, BaseRevision::ObjectId(oid) if oid == consent.expected_head().as_str())
                    }))
            {
                return Err(ValidationError::InvalidBranch(
                    "Branch already exists; resolve it as an existing branch instead of overriding its base".into()
                ).into());
            }
            if let Some(worktree) = self
                .list_checkouts(&journal.request.repository, cancellation)?
                .iter()
                .find(|worktree| {
                    worktree.branch.as_deref() == Some(journal.request.branch.full_ref().as_str())
                        && !(journal.request.replaces_missing
                            && missing_registration(worktree, &journal.request.destination))
                })
            {
                return Err(self.branch_in_use(
                    &journal.request.repository,
                    &journal.common_dir,
                    &journal.request.destination,
                    &journal.request.branch,
                    worktree,
                    cancellation,
                ));
            }
            // Fetch is a mutation too: journal its intention before updating any
            // remote-tracking ref. Force only that cache, never a local branch.
            journal.effects_started = true;
            journal
                .persist(store, &payload)
                .map(|next| payload = next)
                .map_err(|error| {
                    journal_write_failed = true;
                    process_failure(
                        &CommandSpec::new(&self.git),
                        ProcessFailureKind::Refused,
                        &record_unsaved(error),
                        false,
                    )
                })?;
            if let Some(consent) = &journal.pr_checkout {
                self.fetch_reviewed_pr_creation_head(&journal.request, consent, cancellation)?;
                if let Some(existing) = &journal.existing_branch_oid
                    && existing != consent.expected_head().as_str()
                {
                    self.refuse_branch_not_behind_reviewed_head(
                        &journal.request,
                        consent,
                        existing,
                        cancellation,
                    )?;
                }
            } else if let BaseRevision::RemoteRef(reference) = &journal.request.base {
                let base = base_refresh::RemoteBase {
                    reference,
                    track: journal.request.track,
                };
                if let Some(mut failure) = self.refresh_base(
                    &journal.request.repository,
                    &journal.common_dir,
                    &base,
                    cancellation,
                )? {
                    warned = Some(format!(
                        "Remote refresh failed; using cached {reference}: {}",
                        failure.reported_detail()
                    ));
                    let name = reference.strip_prefix("refs/remotes/").unwrap_or(reference);
                    let reason = if failure.kind == ProcessFailureKind::TimedOut {
                        // What Git said until then isn't why it was stopped.
                        failure.stderr.clear();
                        format!("Fetching {name} took too long")
                    } else {
                        format!("Couldn't fetch {name}")
                    };
                    failure.message = format!("{reason}{FROM_CACHE}");
                    // The app shows the first in its notice and the rest on
                    // demand, and this one says what the worktree holds.
                    journal.warnings.insert(0, failure);
                }
            }
            // Resolve exact typed refs before peeling their objects. A full ref
            // passed to rev-parse can still fall through to a similarly named
            // tag or remote if the branch disappeared after input resolution.
            let exact_ref = match &journal.request.base {
                BaseRevision::LocalBranch(branch) => Some(branch.full_ref()),
                BaseRevision::RemoteRef(reference) => Some(reference.clone()),
                BaseRevision::ObjectId(_) => None,
            };
            let base_revision = if let Some(reference) = exact_ref {
                self.resolve_exact_ref_oid(&journal.request.repository, &reference, cancellation)?
                    .to_string()
            } else {
                journal.request.base.revision_argument()
            };
            let resolve = self.git_read(
                &journal.request.repository,
                [
                    OsString::from("rev-parse"),
                    OsString::from("--verify"),
                    OsString::from("--end-of-options"),
                    format!("{base_revision}^{{commit}}").into(),
                ],
            );
            let output = self.run_checked(&resolve, cancellation)?;
            let mut oid = parse_utf8_line(&output.stdout, "base_oid")?;
            if !is_hex_oid(&oid) {
                return Err(ValidationError::InvalidBase(oid).into());
            }
            if let Some(existing) = &journal.existing_branch_oid {
                let current = self.resolve_optional_ref(
                    &journal.request.repository,
                    &journal.request.branch.full_ref(),
                    cancellation,
                )?;
                if current.as_ref().map(Oid::as_str) != Some(existing.as_str()) {
                    return Err(ValidationError::InvalidBranch(
                        "Branch changed while preparing; submit again".into(),
                    )
                    .into());
                }
                if existing != &oid {
                    let ahead = self.git_read(
                        &journal.request.repository,
                        [
                            "merge-base",
                            "--is-ancestor",
                            oid.as_str(),
                            existing.as_str(),
                        ],
                    );
                    let output = self.run(&ahead, cancellation)?;
                    if output.success {
                        // Locally ahead: keep every local commit.
                        oid.clone_from(existing);
                    } else if output.exit_code == Some(1) {
                        self.run_checked(&self.git_read(&journal.request.repository,
                            ["merge-base", "--is-ancestor", existing.as_str(), oid.as_str()]), cancellation)
                            .map_err(|_| ValidationError::InvalidBranch(
                                "Local and upstream branches diverged; reconcile them before creating a worktree".into()))?;
                        self.refuse_branch_in_use(
                            &journal.request,
                            &journal.common_dir,
                            false,
                            cancellation,
                        )?;
                    } else {
                        return Err(git_failure(&ahead, output).into());
                    }
                }
            }
            if journal
                .pr_checkout
                .as_ref()
                .is_some_and(|consent| oid != consent.expected_head().as_str())
            {
                return Err(ValidationError::InvalidBase(
                    "The PR branch no longer serves the reviewed commit; wait for the review to update and try again. No worktree was created".into(),
                ).into());
            }
            journal.base_oid = Some(oid.clone());
            // Persist intention before the first managed-directory or Git effect.
            journal.effects_started = true;
            journal
                .persist(store, &payload)
                .map(|next| payload = next)
                .map_err(|error| {
                    journal_write_failed = true;
                    process_failure(
                        &CommandSpec::new(&self.git),
                        ProcessFailureKind::Refused,
                        &record_unsaved(error),
                        false,
                    )
                })?;
            if cancellation.is_cancelled() {
                return Err(process_failure(
                    &resolve,
                    ProcessFailureKind::Cancelled,
                    "termination requested before Git",
                    false,
                )
                .into());
            }
            self.ensure_creation_destination_ignored(&journal.request, cancellation)?;
            self.ignore_legacy_managed_worktrees(&journal.request.repository, cancellation)?;
            if journal.request.replaces_missing && !journal.request.managed_root.is_dir() {
                // Once the folder is made, nothing tells any more that the
                // missing worktree's disk may have gone since.
                self.replaced_worktree(&journal, cancellation)?;
            }
            fs::create_dir_all(&journal.request.managed_root)
                .map_err(|e| ValidationError::Io(e.to_string()))?;
            let plan = self.plan_worktree_creation(&journal.request)?;
            self.run_checked(&plan.validate_branch, cancellation)?;
            let branch = self.run(&plan.check_branch_absent, cancellation)?;
            if journal.request.replaces_missing {
                // Work may have come into the record since, and `--force` drops
                // whatever is there now.
                replaced = self
                    .replaced_worktree(&journal, cancellation)?
                    .map(|missing| missing.save().map_err(RepositoryError::ReplacesWork))
                    .transpose()?;
            }
            // Only a record that was just checked is replaced.
            let request = CreateWorktreeRequest {
                replaces_missing: replaced.is_some(),
                ..journal.request.clone()
            };
            let mut command = checking_out(if journal.existing_branch_oid.is_some() {
                if !branch.success {
                    return Err(ValidationError::InvalidBranch(
                        "Existing branch disappeared; submit again".into(),
                    )
                    .into());
                }
                self.git_mutation(
                    &journal.request.repository,
                    [
                        OsString::from("worktree"),
                        OsString::from("add"),
                        OsString::from("--lock"),
                        OsString::from("--reason"),
                        format!("cagents:{}", journal.request.operation_id).into(),
                    ]
                    .into_iter()
                    // Takes over only the missing folder's registration:
                    // resolution refused every other checkout of the branch.
                    .chain(request.replaces_missing.then(|| OsString::from("--force")))
                    .chain([
                        OsString::from("--"),
                        journal.request.destination.as_os_str().to_owned(),
                        journal.request.branch.as_str().into(),
                    ]),
                )
            } else {
                if branch.exit_code != Some(1) {
                    return Err(ValidationError::InvalidBranch(
                        "Branch appeared during creation; submit again".into(),
                    )
                    .into());
                }
                self.create_worktree_command(&request, &oid)?
            })
            .termination_grace(CHECKOUT_CLEANUP);
            command.inherited_lease = Some(inherited_worktree_lease(&lease)?);
            emit(WorktreeProgressStage::RunningGit);
            self.run_checked(&command, cancellation)?;
            if let Some(saved) = replaced
                .as_ref()
                .and_then(|kept| kept.after_removal(&journal.request.destination))
            {
                journal.warnings.push(process_failure(
                    &command,
                    ProcessFailureKind::Io,
                    &saved,
                    true,
                ));
                warned.get_or_insert(saved);
            }
            if journal
                .existing_branch_oid
                .as_ref()
                .is_some_and(|existing| existing != &oid)
            {
                // Whoever took the branch since the last look keeps it, and
                // the worktree just made beside theirs goes.
                if let Err(error) = self.refuse_branch_in_use(
                    &journal.request,
                    &journal.common_dir,
                    true,
                    cancellation,
                ) {
                    if let Err(kept) = self.undo_worktree_just_made(&journal.request, &lease) {
                        tracing::warn!(%kept, "could not remove the worktree of a refused creation");
                    }
                    return Err(error);
                }
                let mut advance = self.advance_command(&journal.request.destination, &oid);
                advance.inherited_lease = Some(inherited_worktree_lease(&lease)?);
                self.run_checked(&advance, cancellation)?;
            }
            journal.checkout_completed = true;
            journal
                .persist(store, &payload)
                .map(|next| payload = next)
                .map_err(|error| {
                    journal_write_failed = true;
                    process_failure(
                        &CommandSpec::new(&self.git),
                        ProcessFailureKind::Refused,
                        &record_unsaved(error),
                        false,
                    )
                })?;
            if journal.request.track && !cancellation.is_cancelled() {
                if let Some(consent) = &journal.pr_checkout {
                    // Preserve an upstream selected by a post-checkout hook or
                    // another admitted product action instead of overwriting it.
                    self.reviewed_pr_creation_endpoint_at(
                        &journal.request,
                        consent,
                        &journal.request.destination,
                        cancellation,
                    )?;
                    self.validate_pr_creation_tracking_at(
                        &journal.request,
                        consent,
                        &journal.request.destination,
                        false,
                        cancellation,
                    )?;
                }
                let mut upstream = self.set_upstream_command(&journal.request)?;
                upstream.inherited_lease = Some(inherited_worktree_lease(&lease)?);
                self.run_checked(&upstream, cancellation)?;
            }
            // Only the branch view reads it, so the worktree is as good
            // without it.
            if journal.existing_branch_oid.is_none()
                && journal.pr_checkout.is_none()
                && !cancellation.is_cancelled()
                && let Err(error) = self.record_base(&journal.request, &lease, cancellation)
            {
                tracing::warn!(%error, "could not note what the new branch was started from");
            }
            // Keep Git's operation-id lock until after durable settlement. It is
            // ownership evidence, not permission to replay or mutate on restart.
            Ok(())
        })();
        journal.detail = match attempt {
            Ok(()) => warned.unwrap_or_else(|| GIT_FINISHED.into()),
            Err(error) => {
                let reason = error.to_string();
                let detail = replaced
                    .as_ref()
                    .map_or_else(|| reason.clone(), |kept| kept.after_failure(reason.clone()));
                if detail != reason {
                    // It also names a snapshot that stays. The failure itself
                    // stays last, since its kind says whether Git ended by
                    // itself and settling may reword it.
                    journal.warnings.push(process_failure(
                        &CommandSpec::new(&self.git),
                        ProcessFailureKind::Io,
                        &detail,
                        true,
                    ));
                }
                journal.warnings.push(repository_warning(&self.git, error));
                detail
            }
        };
        if journal_write_failed {
            emit(WorktreeProgressStage::Finished);
            return failure_report(WorktreeOperationState::JournalWriteFailed, journal.detail);
        }
        emit(WorktreeProgressStage::Reconciling);
        journal.state = WorktreeOperationState::ReconcileRequired;
        if let Err(error) = journal.persist(store, &payload).map(|next| payload = next) {
            emit(WorktreeProgressStage::Finished);
            return failure_report(
                WorktreeOperationState::JournalWriteFailed,
                record_unsaved(error),
            );
        }
        // Closing our reference allows a fresh independent flock to prove that
        // no inherited child/escaped hook reference is still live, or that it
        // outlived its Git.
        drop(lease);
        self.settle_worktree_journal(&mut journal, Some(created_at), CLEANUP_GRACE);
        if journal.state == WorktreeOperationState::Created {
            // Never discard the ownership marker before success is durable.
            if let Err(error) = journal.persist(store, &payload).map(|next| payload = next) {
                emit(WorktreeProgressStage::Finished);
                return failure_report(
                    WorktreeOperationState::JournalWriteFailed,
                    record_unsaved(error),
                );
            }
            self.unlock_created_worktree(&mut journal);
        }
        let report = finish_worktree_journal(store, &journal, &payload, created_at, &emit);
        self.guard_created_pr_checkout_report(&journal, report)
    }

    /// Re-evaluates prior `OutcomeUnknown` rows for the same worktree identity
    /// before checking the identity lease. If the user already cleaned up what
    /// an earlier interrupted creation left behind (or its child finished),
    /// settling moves the prior row to `RolledBack` or `Applied` so the retry
    /// can proceed without restarting.
    fn settle_conflicting_worktree_creations<S: WorktreeOperationStore>(
        &self,
        store: &S,
        operation: &PendingOperation,
    ) -> Result<(), S::Error> {
        for prior_op in store.journaled_worktree_operations()? {
            if prior_op.entity_id != operation.entity_id
                || prior_op.id == operation.id
                || prior_op.status != PendingOperationStatus::NeedsReconciliation
            {
                continue;
            }
            let Some(mut prior) = WorktreeJournal::decode(&prior_op) else {
                continue;
            };
            if prior.state != WorktreeOperationState::OutcomeUnknown {
                continue;
            }
            self.settle_worktree_journal(
                &mut prior,
                Some(prior_op.created_at_unix_ms),
                Duration::ZERO,
            );
            if matches!(
                prior.state,
                WorktreeOperationState::NotCreated | WorktreeOperationState::Created
            ) {
                // Ignore CAS conflicts: another caller already updated this row.
                let _ = prior.persist(store, &prior_op.payload);
            }
        }
        Ok(())
    }

    /// The applied creations that `journal` replaces. Recreating a missing
    /// worktree takes over the one that made it. Any other creation follows
    /// those of the same worktree that is gone: an agent, another window or
    /// the daemon removes one without telling this store, and asking for it
    /// again says that it may be made again. A replay of the request that made
    /// it says nothing of the kind, and the store never replaces an operation
    /// with itself.
    fn replaced_worktree_creations<S: WorktreeOperationStore>(
        &self,
        store: &S,
        journal: &WorktreeJournal,
        cancellation: &CancellationToken,
    ) -> Result<Vec<PendingOperation>, S::Error> {
        let missing = if journal.request.replaces_missing {
            missing_registration_at(&journal.common_dir, &journal.request.destination)
        } else {
            None
        };
        let identity = journal_identity(&journal.common_dir, &journal.request);
        applied_worktree_creations(store, |prior| {
            missing
                .as_ref()
                .is_some_and(|missing| prior.created(missing))
                || (journal_identity(&prior.common_dir, &prior.request) == identity
                    && self.created_worktree_is_gone(prior, cancellation))
        })
    }

    /// Whether what `journal` made is neither in its folder nor registered with
    /// Git at any path. Without the administrative directory, which follows a
    /// worktree that is moved, only Git's list can tell. Whatever can't be
    /// read counts as still there.
    fn created_worktree_is_gone(
        &self,
        journal: &WorktreeJournal,
        cancellation: &CancellationToken,
    ) -> bool {
        let gone = |path: &Path| matches!(fs::symlink_metadata(path), Err(error) if error.kind() == io::ErrorKind::NotFound);
        let request = &journal.request;
        if !gone(&request.destination) {
            return false;
        }
        if let Some(admin_dir) = &journal.admin_dir {
            return gone(admin_dir);
        }
        let branch = request.branch.full_ref();
        self.list_worktrees(&request.repository, cancellation)
            .is_ok_and(|listed| {
                listed.iter().all(|worktree| {
                    worktree.path != request.destination
                        && worktree.branch.as_deref() != Some(branch.as_str())
                })
            })
    }

    pub(super) fn prepare_worktree_journal(
        &self,
        request: &CreateWorktreeRequest,
        generation: u64,
        cancellation: &CancellationToken,
    ) -> Result<WorktreeJournal, RepositoryError> {
        ValidatedBranchName::parse(request.branch.as_str())?;
        request.base.validate()?;
        if request.track && matches!(request.base, BaseRevision::ObjectId(_)) {
            return Err(ValidationError::TrackingRequiresBranch.into());
        }
        let common_dir = self.common_dir(&request.repository, cancellation)?;
        let mut request = request.clone();
        request.managed_root = canonical_future_path(&request.managed_root)
            .map_err(|e| ValidationError::Io(e.to_string()))?;
        request.destination = canonical_future_path(&request.destination)
            .map_err(|e| ValidationError::Io(e.to_string()))?;
        if let Some(ignore_root) = &mut request.managed_ignore_root {
            *ignore_root = canonical_future_path(ignore_root)
                .map_err(|error| ValidationError::Io(error.to_string()))?;
            if *ignore_root != request.managed_root && *ignore_root != request.destination {
                return Err(ValidationError::DestinationOutsideRoot.into());
            }
        }
        if !destination_within_managed_root(&request.destination, &request.managed_root) {
            return Err(ValidationError::DestinationOutsideRoot.into());
        }
        let lease_path =
            common_dir.join(format!("cagents-operation-{}.lease", request.operation_id));
        let existing_branch_oid = self
            .resolve_optional_ref(
                &request.repository,
                &request.branch.full_ref(),
                cancellation,
            )?
            .map(|oid| oid.to_string());
        let warnings = request.resolution_warnings.clone();
        Ok(WorktreeJournal {
            version: 1,
            request,
            common_dir,
            generation,
            state: WorktreeOperationState::Prepared,
            lease_path,
            lease_identity: None,
            effects_started: false,
            checkout_completed: false,
            base_oid: None,
            existing_branch_oid,
            pr_checkout: None,
            admin_dir: None,
            outcome: None,
            warnings,
            detail: "It was interrupted before it was finished".into(),
        })
    }

    pub(super) fn settle_worktree_journal(
        &self,
        journal: &mut WorktreeJournal,
        created_at_unix_ms: Option<i64>,
        lease_grace: Duration,
    ) {
        journal.outcome = None;
        let (_lease, alone) = match settlement_lease(journal, lease_grace) {
            Ok((lease, alone)) => {
                if journal
                    .lease_identity
                    .is_some_and(|recorded| !is_recorded_lease(&lease, recorded))
                {
                    journal.state = WorktreeOperationState::OutcomeUnknown;
                    journal.detail = "A Git command it started may still be running".into();
                    return;
                }
                (Some(lease), alone)
            }
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    && (!journal.effects_started
                        || created_at_unix_ms.is_some_and(predates_current_boot)) =>
            {
                (None, true)
            }
            Err(error) => {
                journal.state = WorktreeOperationState::OutcomeUnknown;
                journal.detail = format!("A Git command it started may still be running: {error}");
                return;
            }
        };
        self.reconcile_quiescent_worktree_journal(journal);
        // Beside something that still runs, only the finished worktree itself
        // is evidence. Its absence may not last.
        if !alone && journal.state != WorktreeOperationState::Created {
            journal.state = WorktreeOperationState::OutcomeUnknown;
            journal.outcome = None;
            journal.detail =
                "Something it started is still running, and the worktree isn't as it was made"
                    .into();
        }
    }

    /// Reconciles while the caller excludes the operation's Git effects.
    pub(super) fn reconcile_quiescent_worktree_journal(&self, journal: &mut WorktreeJournal) {
        // A `rev-parse` that could not run says nothing about the repository:
        // a spawn refused under load, or a Git that is gone, leaves the
        // outcome unknown until the next settlement, and is reported as that
        // rather than as evidence that the repository moved.
        let current_common = match self.run_checked(
            &self.git_read(
                &journal.request.repository,
                ["rev-parse", "--path-format=absolute", "--git-common-dir"],
            ),
            &CancellationToken::new(),
        ) {
            Ok(output) => parse_path_line(&output.stdout, "common_dir")
                .ok()
                .and_then(|path| fs::canonicalize(path).ok()),
            Err(failure) => {
                journal.state = WorktreeOperationState::OutcomeUnknown;
                journal.detail = format!("The repository couldn't be read: {failure}");
                return;
            }
        };
        if current_common.as_ref() != Some(&journal.common_dir)
            || canonical_future_path(&journal.request.managed_root)
                .ok()
                .as_ref()
                != Some(&journal.request.managed_root)
            || canonical_future_path(&journal.request.destination)
                .ok()
                .as_ref()
                != Some(&journal.request.destination)
        {
            journal.state = WorktreeOperationState::OutcomeUnknown;
            journal.detail =
                "The repository or the worktree's folder was moved or replaced meanwhile".into();
            return;
        }
        let failure = process_failure(
            &CommandSpec::new(&self.git),
            ProcessFailureKind::Io,
            &journal.detail,
            journal.effects_started,
        );
        let residual = match self.reconcile_worktree(&journal.request, &CancellationToken::new()) {
            Ok(residual) => residual,
            Err(error) => {
                journal.state = WorktreeOperationState::OutcomeUnknown;
                journal.detail = format!("The repository couldn't be read: {error}");
                return;
            }
        };
        // Canonical paths and the .git backlink must agree, not just the list entry.
        let owned = residual
            .registered_worktree
            .as_ref()
            .is_some_and(|worktree| {
                worktree.branch.as_deref() == Some(journal.request.branch.full_ref().as_str())
                    && journal
                        .base_oid
                        .as_ref()
                        .is_some_and(|oid| worktree.head_oid.as_ref() == Some(oid))
                    && worktree.lock.reason.as_deref()
                        == Some(format!("cagents:{}", journal.request.operation_id).as_str())
            });
        let admin_dir = self.created_admin_dir(journal);
        if residual.branch_exists && owned && admin_dir.is_some() {
            if let Some(consent) = &journal.pr_checkout {
                let token = CancellationToken::new();
                let source = self
                    .reviewed_pr_creation_endpoint(&journal.request, consent, &token)
                    .and_then(|_| {
                        self.reviewed_pr_creation_endpoint_at(
                            &journal.request,
                            consent,
                            &journal.request.destination,
                            &token,
                        )
                    })
                    .and_then(|_| {
                        self.validate_pr_creation_tracking(&journal.request, consent, true, &token)
                    });
                if let Err(error) = source {
                    journal.state = WorktreeOperationState::OutcomeUnknown;
                    journal.detail = format!(
                        "The pull request's branch or its settings changed meanwhile: {error}. The worktree is there; look at it before you use it"
                    );
                    journal.outcome =
                        Some(WorktreeCreationOutcome::OutcomeUnknown { failure, residual });
                    return;
                }
            }
            // Hooks run after the files are there, and stop with Git.
            if !journal.checkout_completed
                && let Some(warning) = journal.warnings.last_mut()
                && warning.kind == ProcessFailureKind::Cancelled
            {
                warning.message =
                    "It was cancelled when its files were complete, so a hook that sets it up may not have finished"
                        .into();
            }
            journal.admin_dir = admin_dir;
            journal.state = WorktreeOperationState::Created;
            journal.outcome = Some(WorktreeCreationOutcome::Created {
                worktree: residual.registered_worktree.expect("ownership checked"),
                warnings: journal.warnings.clone(),
            });
            journal.detail = if journal.warnings.is_empty() {
                "Its branch and folder are there".into()
            } else {
                format!("Created with warning: {}", journal.detail)
            };
        } else if residual.registered_worktree.as_ref().is_none_or(|worktree| {
            // Git locks the one it makes from the start, so an unlocked record
            // is still the missing worktree's own.
            journal.request.replaces_missing
                && missing_registration(worktree, &journal.request.destination)
        })
            // Without a base this creation never came to make a folder either.
            && (residual.destination == DestinationResidualState::Absent
                || journal.base_oid.is_none())
            && (!residual.branch_exists || self.branch_holds_nothing_new(journal))
        {
            // Without a base this creation never came to touch the branch.
            if journal.base_oid.is_some()
                && branch_locked(&journal.common_dir, &journal.request.branch)
            {
                journal.state = WorktreeOperationState::OutcomeUnknown;
                journal.detail = format!(
                    "Git is changing the branch {}, or was cut short while it did, so it isn't known yet whether anything was made",
                    journal.request.branch.as_str()
                );
                journal.outcome =
                    Some(WorktreeCreationOutcome::OutcomeUnknown { failure, residual });
                return;
            }
            if residual.branch_exists && journal.existing_branch_oid.is_none() {
                journal.detail = format!(
                    "The branch {} was left without a worktree. Create the worktree again, with the base left empty, to use that branch.{}",
                    journal.request.branch.as_str(),
                    failure_reason(journal)
                );
            }
            journal.state = WorktreeOperationState::NotCreated;
            if journal.detail == GIT_FINISHED {
                journal.detail = "Git finished, but the worktree isn't there".into();
            }
            journal.outcome = Some(WorktreeCreationOutcome::NotCreated { failure });
        } else {
            journal.state = WorktreeOperationState::OutcomeUnknown;
            journal.detail = unfinished_detail(journal, &residual);
            journal.outcome = Some(WorktreeCreationOutcome::OutcomeUnknown { failure, residual });
        }
    }

    /// Moves the branch checked out in `worktree` forward to `oid`. Git
    /// refuses if that would replace a file it doesn't track, ignored or not.
    pub(super) fn advance_command(&self, worktree: &Path, oid: &str) -> CommandSpec {
        checking_out(self.git_mutation(
            worktree,
            [
                // Maintenance would outlive the merge and hold the lease.
                "-c",
                "maintenance.auto=false",
                "-c",
                "gc.auto=0",
                "merge",
                "--ff-only",
                "--no-edit",
                "--no-overwrite-ignore",
                oid,
            ],
        ))
    }

    /// Refuses a branch that is about to move forward while a worktree has it
    /// checked out or is rebasing it. The fetch may have taken long enough for
    /// that to begin since the creation did. Git itself refuses most of these
    /// when it adds the worktree, but not a branch that a rebase of another
    /// one moves with it, nor any when it replaces a missing worktree.
    /// `made` is whether the creation's own worktree has the branch already.
    pub(super) fn refuse_branch_in_use(
        &self,
        request: &CreateWorktreeRequest,
        common_dir: &Path,
        made: bool,
        cancellation: &CancellationToken,
    ) -> Result<(), RepositoryError> {
        if rebase_updates_branch(common_dir, &request.branch) {
            return Err(ValidationError::InvalidBranch(format!(
                "A rebase that isn't finished moves the branch {} too. Finish or abort the rebase, then try again",
                request.branch.as_str()
            ))
            .into());
        }
        for worktree in self.list_checkouts(&request.repository, cancellation)? {
            let missing = !worktree.path.exists();
            if (made && worktree.path == request.destination)
                || (request.replaces_missing
                    && missing_registration(&worktree, &request.destination))
            {
                continue;
            }
            // A rebase detaches HEAD and moves its branch when it finishes,
            // which it can't once the branch has moved.
            let holds = worktree.branch.as_deref() == Some(request.branch.full_ref().as_str())
                || (worktree.detached
                    && !missing
                    && self
                        .operation_state(&worktree.path, false, cancellation)?
                        .is_some_and(|operation| {
                            operation.kind == OperationKind::Rebase
                                && operation.subject.as_deref() == Some(request.branch.as_str())
                        }));
            if holds {
                return Err(ValidationError::BranchCheckedOut {
                    branch: request.branch.as_str().to_owned(),
                    path: worktree.path,
                    missing,
                }
                .into());
            }
        }
        Ok(())
    }

    /// Removes the worktree that this creation has just made, unless there is
    /// anything in it that Git didn't check out, such as what a hook made.
    /// Without `--force`, Git looks again itself.
    fn undo_worktree_just_made(
        &self,
        request: &CreateWorktreeRequest,
        lease: &fs::File,
    ) -> Result<(), RepositoryError> {
        let cancellation = CancellationToken::new();
        let found = self.run_checked(
            &self.git_read(
                &request.destination,
                [
                    "status",
                    "--porcelain=v2",
                    "-z",
                    "--untracked-files=all",
                    "--ignored",
                ],
            ),
            &cancellation,
        )?;
        if !found.stdout.is_empty() {
            return Err(
                ValidationError::Io("it holds files that Git didn't check out".into()).into(),
            );
        }
        for action in ["unlock", "remove"] {
            let mut command = self.git_mutation(
                &request.repository,
                [
                    OsString::from("worktree"),
                    OsString::from(action),
                    request.destination.as_os_str().to_owned(),
                ],
            );
            command.inherited_lease = Some(inherited_worktree_lease(lease)?);
            self.run_checked(&command, &cancellation)?;
        }
        Ok(())
    }

    /// Whether the branch is as it was before this creation or, where there
    /// was none, as Git makes it before it checks it out. Git keeps such a
    /// branch when the checkout fails or is cancelled. One checked out
    /// somewhere may be this creation's worktree, moved.
    fn branch_holds_nothing_new(&self, journal: &WorktreeJournal) -> bool {
        let Some(expected) = journal
            .existing_branch_oid
            .as_ref()
            .or(journal.base_oid.as_ref())
        else {
            return false;
        };
        let repository = &journal.request.repository;
        let reference = journal.request.branch.full_ref();
        let token = CancellationToken::new();
        self.resolve_optional_ref(repository, &reference, &token)
            .ok()
            .flatten()
            .is_some_and(|current| current.as_str() == expected)
            && (journal.existing_branch_oid.is_some()
                || self
                    .list_worktrees(repository, &token)
                    .is_ok_and(|worktrees| {
                        worktrees
                            .iter()
                            .all(|worktree| worktree.branch.as_deref() != Some(reference.as_str()))
                    }))
    }

    /// The created worktree's administrative directory, when the destination
    /// is evidently the worktree this journal created.
    pub(super) fn created_admin_dir(&self, journal: &WorktreeJournal) -> Option<PathBuf> {
        let token = CancellationToken::new();
        let git_dir = self.registered_worktree_admin_dir(journal, &token)?;
        if journal.checkout_completed {
            return Some(git_dir);
        }
        // HEAD and backlinks precede checkout in Git. Without a recorded
        // successful exit, require a real index and a clean index/worktree
        // comparison; partial checkout and subsequent edits remain unknown.
        let clean = fs::symlink_metadata(git_dir.join("index"))
            .is_ok_and(|metadata| metadata.is_file())
            && self
                .run_checked(
                    &self.git_read(
                        &journal.request.destination,
                        ["status", "--porcelain=v2", "-z", "--untracked-files=all"],
                    ),
                    &token,
                )
                .is_ok_and(|output| output.stdout.is_empty());
        clean.then_some(git_dir)
    }

    pub(super) fn registered_worktree_admin_dir(
        &self,
        journal: &WorktreeJournal,
        cancellation: &CancellationToken,
    ) -> Option<PathBuf> {
        let destination = &journal.request.destination;
        if fs::canonicalize(destination).ok().as_ref() != Some(destination) {
            return None;
        }
        let git_dir = self.git_dir(destination, cancellation).ok()?;
        // A linked worktree must resolve to its own administrative directory,
        // whose backlink names exactly this destination's .git file.
        if git_dir.parent() != Some(journal.common_dir.join("worktrees").as_path())
            || fs::read(git_dir.join("gitdir"))
                .ok()
                .map(|bytes| bytes_to_path(trim_one_line_ending(&bytes)))
                .as_ref()
                != Some(&destination.join(".git"))
            || fs::read(git_dir.join("commondir"))
                .ok()
                .map(|bytes| git_dir.join(bytes_to_path(trim_one_line_ending(&bytes))))
                .and_then(|path| fs::canonicalize(path).ok())
                .as_ref()
                != Some(&journal.common_dir)
        {
            return None;
        }
        Some(git_dir)
    }

    /// Only the original live request may clean up its own Git lock. Startup
    /// reconciliation deliberately never calls this mutating helper.
    pub(super) fn unlock_created_worktree(&self, journal: &mut WorktreeJournal) {
        let cleanup = (|| -> Result<(), RepositoryError> {
            let (lease, _) = settlement_lease(journal, CLEANUP_GRACE)
                .map_err(|error| ValidationError::Io(error.to_string()))?;
            if lease_file_identity(&lease).ok() != journal.lease_identity {
                return Err(ValidationError::Io(
                    "operation lease identity changed; left worktree locked".into(),
                )
                .into());
            }
            let worktree = self
                .list_worktrees(&journal.request.repository, &CancellationToken::new())?
                .into_iter()
                .find(|worktree| worktree.path == journal.request.destination)
                .ok_or_else(|| {
                    ValidationError::Io("created worktree is no longer registered".into())
                })?;
            if worktree.lock.reason.as_deref()
                != Some(format!("cagents:{}", journal.request.operation_id).as_str())
                || worktree.branch.as_deref() != Some(journal.request.branch.full_ref().as_str())
            {
                return Err(ValidationError::Io(
                    "worktree lock ownership changed; left lock untouched".into(),
                )
                .into());
            }
            let mut unlock = self.git_mutation(
                &journal.request.repository,
                [
                    OsString::from("worktree"),
                    OsString::from("unlock"),
                    journal.request.destination.as_os_str().to_owned(),
                ],
            );
            unlock.inherited_lease = Some(inherited_worktree_lease(&lease)?);
            self.run_checked(&unlock, &CancellationToken::new())?;
            if let Some(WorktreeCreationOutcome::Created { worktree, .. }) = &mut journal.outcome {
                worktree.lock = WorktreeLock::default();
            }
            Ok(())
        })();
        if let Err(error) = cleanup {
            journal.detail = format!("{}; worktree unlock warning: {error}", journal.detail);
            journal.warnings.push(repository_warning(&self.git, error));
        }
        if let Some(WorktreeCreationOutcome::Created { warnings, .. }) = &mut journal.outcome {
            warnings.clone_from(&journal.warnings);
        }
    }

    /// Rehydrates all journaled rows, including durable terminal results. Only
    /// unresolved well-formed rows are inspected; nothing is ever replayed.
    pub fn rehydrate_worktree_operations<S: WorktreeOperationStore>(
        &self,
        store: &S,
    ) -> Result<Vec<WorktreeOperationReport>, S::Error> {
        let mut reports = Vec::new();
        for operation in store.journaled_worktree_operations()? {
            reports.push(self.settle_worktree_operation(store, &operation));
        }
        Ok(reports)
    }

    /// [`Self::rehydrate_worktree_operations`] for one creation, or `None` if
    /// `store` has none of that identity. It must not be under way here.
    pub fn rehydrate_worktree_operation<S: WorktreeOperationStore>(
        &self,
        store: &S,
        id: OperationId,
    ) -> Result<Option<WorktreeOperationReport>, S::Error> {
        let operation = store.journaled_worktree_operation(id)?;
        Ok(operation.map(|operation| self.settle_worktree_operation(store, &operation)))
    }

    fn settle_worktree_operation(
        &self,
        store: &impl WorktreeOperationStore,
        operation: &PendingOperation,
    ) -> WorktreeOperationReport {
        let Some(mut journal) = WorktreeJournal::decode(operation) else {
            return WorktreeOperationReport {
                operation_id: operation.id,
                generation: operation.base_generation,
                request: None,
                state: WorktreeOperationState::MalformedPayload,
                outcome: None,
                detail: "cagents can't read its record of this creation".into(),
                created_at_unix_ms: operation.created_at_unix_ms,
            };
        };
        if !matches!(
            operation.status,
            PendingOperationStatus::Pending | PendingOperationStatus::NeedsReconciliation
        ) {
            return self.guard_created_pr_checkout_report(
                &journal,
                journal.report(operation.created_at_unix_ms),
            );
        }
        // Settlement at launch races every process the daemon is starting -
        // restored terminals, status polls - and each of those briefly holds a
        // copy of this lease between fork and exec. Read without grace, that
        // copy was "a live child" and an operation that had in fact settled was
        // handed to the user to reconcile by hand. The grace is the same bound
        // the in-process path accepts, and costs nothing uncontended.
        self.settle_worktree_journal(
            &mut journal,
            Some(operation.created_at_unix_ms),
            CLEANUP_GRACE,
        );
        finish_worktree_journal(
            store,
            &journal,
            &operation.payload,
            operation.created_at_unix_ms,
            &|_| {},
        )
    }
}

/// Whether a row timestamp (in Unix milliseconds) predates this boot by at
/// least two seconds, so no process from that creation can still run.
fn predates_current_boot(created_at_unix_ms: i64) -> bool {
    let Ok(created_ms) = u128::try_from(created_at_unix_ms) else {
        return false;
    };
    if created_ms == 0 {
        return false;
    }
    let Ok(uptime) = crate::process::clock::since_boot() else {
        return false;
    };
    let Some(boot_time) = std::time::SystemTime::now().checked_sub(uptime) else {
        return false;
    };
    let Some(limit) = boot_time.checked_sub(Duration::from_secs(2)) else {
        return false;
    };
    let Ok(limit) = limit.duration_since(std::time::UNIX_EPOCH) else {
        return false;
    };
    created_ms < limit.as_millis()
}

/// The journal couldn't take what became of a creation, as a person reads it.
fn record_unsaved(error: impl std::fmt::Display) -> String {
    format!("cagents couldn't save how far this creation got: {error}")
}

fn finish_worktree_journal(
    store: &impl WorktreeOperationStore,
    journal: &WorktreeJournal,
    prior: &serde_json::Value,
    created: i64,
    emit: &impl Fn(WorktreeProgressStage),
) -> WorktreeOperationReport {
    let mut report = journal.report(created);
    if let Err(error) = journal.persist(store, prior) {
        report.state = WorktreeOperationState::JournalWriteFailed;
        report.outcome = None;
        report.detail = record_unsaved(error);
    }
    emit(WorktreeProgressStage::Finished);
    report
}

#[cfg(unix)]
pub(super) fn lease_file_identity(file: &fs::File) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = file.metadata()?;
    Ok((metadata.dev(), metadata.ino()))
}

/// Notes in a creation's lease file which boot it began in. The file is the
/// creation's own, and whatever could hold its lock ends with that boot.
fn record_boot(lease: &fs::File) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    let boot = crate::model::current_boot_id()?;
    lease.write_all_at(format!("{}\n", boot.as_str()).as_bytes(), 0)?;
    lease.sync_all()
}

/// Whether the creation with this lease file began before the computer last
/// started. One that doesn't say so, or not completely, may still run.
fn is_from_an_earlier_boot(lease: &fs::File) -> bool {
    use std::os::unix::fs::FileExt;
    let mut bytes = [0_u8; 256];
    let Ok(length) = lease.read_at(&mut bytes, 0) else {
        return false;
    };
    bytes[..length].strip_suffix(b"\n").is_some_and(|recorded| {
        !recorded.is_empty()
            && crate::model::current_boot_id()
                .is_ok_and(|current| current.as_str().as_bytes() != recorded)
    })
}

/// Whether `lease` is the file whose device and inode a creation recorded. The
/// device tells a file from its copy in another filesystem, which something
/// may still hold instead. It says nothing once the computer has restarted:
/// nothing held then is held now, and some filesystems, as Btrfs, get another
/// device number each time.
pub(super) fn is_recorded_lease(lease: &fs::File, recorded: (u64, u64)) -> bool {
    lease_file_identity(lease).is_ok_and(|identity| {
        identity == recorded || (identity.1 == recorded.1 && is_from_an_earlier_boot(lease))
    })
}

/// Whether an unfinished `git rebase --update-refs` in some worktree moves
/// `branch` along with its own. Git lists those as a reference and two commits,
/// each on a line, beside the state of the rebase.
fn rebase_updates_branch(common_dir: &Path, branch: &ValidatedBranchName) -> bool {
    let reference = branch.full_ref();
    let linked = fs::read_dir(common_dir.join("worktrees"))
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.path());
    std::iter::once(common_dir.to_path_buf())
        .chain(linked)
        .any(|git_dir| {
            fs::read_to_string(git_dir.join("rebase-merge/update-refs"))
                .is_ok_and(|updated| updated.lines().any(|line| line == reference))
        })
}

/// Why a creation stopped, to go after what it left. It comes from the
/// warnings, which every settlement of the journal finds unchanged. Those from
/// before Git began on the worktree are no reason.
pub(super) fn failure_reason(journal: &WorktreeJournal) -> String {
    let mut warnings = journal.warnings.iter().rev().filter(|warning| {
        !journal.request.resolution_warnings.contains(warning)
            && ![FROM_CACHE, FROM_CACHE_BEFORE]
                .iter()
                .any(|ending| warning.message.ends_with(ending))
    });
    let Some(failure) = warnings.next() else {
        return String::new();
    };
    // The one before it may say the same and also name a snapshot that stays.
    // Another that names one tells of commits that were saved, not of this.
    let texts = [failure.to_string(), failure.message.clone()];
    let told = warnings
        .next()
        .filter(|warning| {
            warning.message.contains(SNAPSHOT_REFS)
                && texts
                    .iter()
                    .any(|text| warning.message.contains(text.trim_end_matches('.')))
        })
        .map_or_else(
            || failure.reported_detail(),
            |warning| warning.message.clone(),
        );
    format!(" ({told})")
}

/// What a creation that stopped partway left, and the way on from it. The
/// journal keeps this branch and folder together to itself, so either has to
/// change.
fn unfinished_detail(journal: &WorktreeJournal, residual: &WorktreeResidualState) -> String {
    let request = &journal.request;
    let reason = failure_reason(journal);
    if residual.branch_exists
        && residual.registered_worktree.is_none()
        && residual.destination == DestinationResidualState::Absent
    {
        format!(
            "The branch {} was left without a worktree. Create the worktree under another name, or choose another destination to use that branch.{reason}",
            request.branch.as_str()
        )
    } else if journal.pr_checkout.is_some() {
        format!(
            "The worktree at {} wasn't finished. Check the pull request out again to go on with it.{reason}",
            request.destination.display()
        )
    } else {
        format!(
            "The worktree wasn't finished. If {} exists, check it for anything you need, then create the worktree under another name.{reason}",
            request.destination.display()
        )
    }
}
