//! Worktree creations a window on another computer asked this one for.
//!
//! Each runs on its own thread against a journal of this daemon's, so it
//! outlives the window, its link and a daemon that dies: the next one settles
//! what it left from the evidence in the repository, as an app's own journal
//! is settled when it opens. A daemon upgrade or shutdown is refused while a
//! creation runs, as for a removal.
//!
//! A worktree made by a device operation, as for a phone, has no journal: its
//! request makes it and is only counted here while it does.
//!
//! Lock order: `settling`, then `journal`, then `creations`, then `unheard`. The
//! journal lock is held while a creation is admitted and while the journal is
//! opened, which settles all of it, never while one runs, so that can't touch a
//! journal entry whose creation is under way. Settling a known one again and
//! letting go of an interrupted pull request checkout only borrow the store:
//! they take each creation's own lease first.

use crate::{
    model::OperationId,
    persistence::{StateStore, StoreError},
    process::CancellationToken,
    repository::{
        CreateWorktreeRequest, PendingOperation, PendingOperationStatus, PrWorktreeCreationConsent,
        RepositoryError, RepositoryService, WorktreeCreationOutcome, WorktreeLock,
        WorktreeLockStatus, WorktreeOperationReport, WorktreeOperationState, WorktreeProgress,
        WorktreeProgressEvent, WorktreeProgressStage,
    },
    worktree_creation::{self, Issue, MAX_OPERATIONS, MAX_OPERATIONS_BYTES, Operation, Progress},
};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicUsize, Ordering},
        mpsc::{self, SyncSender},
    },
    time::{Duration, Instant},
};

pub(super) const FILE_NAME: &str = "worktree-creations.sqlite3";

/// Opens the copy at `path` and reads what it says is under way, without
/// settling any of it: that is about real checkouts.
pub(super) fn try_out(path: &Path) -> Result<(), String> {
    let boot = crate::model::current_boot_id().map_err(|error| error.to_string())?;
    let store = StateStore::open(path, boot).map_err(|error| error.to_string())?;
    store
        .journaled_worktree_operations()
        .map_err(|error| error.to_string())?;
    Ok(())
}

/// Writes to the copy at `path` as creations do.
pub(super) fn try_writing(path: &Path) -> Result<(), String> {
    let boot = crate::model::current_boot_id().map_err(|error| error.to_string())?;
    let store = StateStore::open(path, boot).map_err(|error| error.to_string())?;
    let ids = [OperationId::new(), OperationId::new()];
    let (started, done) = (serde_json::json!({}), serde_json::json!({"done": true}));
    let write = || -> Result<(), StoreError> {
        for id in ids {
            store.begin_operation(&PendingOperation {
                id,
                entity_kind: "worktree_creation".into(),
                // One lease each.
                entity_id: id.to_string(),
                action: "try-out".into(),
                base_generation: 0,
                payload: started.clone(),
                status: PendingOperationStatus::Pending,
                created_at_unix_ms: 1,
                updated_at_unix_ms: 1,
            })?;
        }
        for id in ids {
            store.update_operation(id, &started, &done, PendingOperationStatus::Applied)?;
        }
        ids.into_iter()
            .try_for_each(|id| store.release_worktree_creation(id))
    };
    write().map_err(|error| error.to_string())
}

/// Creations running at once. Each is a checkout, so more would only slow the
/// others down.
const MAX_RUNNING: usize = 8;

/// How often, and how many times, a starting daemon looks whether a Git that
/// outlived the last one is done. What no evidence can settle waits for a
/// window to ask.
const RECOVERY_WAIT: Duration = Duration::from_secs(30);
const RECOVERY_TRIES: usize = 20;

/// Far more than the requests a stalled link can still deliver.
const MAX_UNHEARD: usize = 1024;

/// A device creation is never retried under its own identity.
const GENERATION: u64 = 1;

#[derive(Default)]
pub(in crate::host) struct Creations {
    /// Opened by the first request that needs it, or at the start where an
    /// earlier daemon left one: most daemons serve none.
    journal: Mutex<Option<Arc<StateStore>>>,
    creations: Mutex<HashMap<OperationId, Creation>>,
    /// Held while creations are settled again, by one caller at a time.
    settling: Mutex<()>,
    /// Creations that a window was told never arrived, so that a request for
    /// one still on its way to here starts nothing. The oldest go first.
    unheard: Mutex<VecDeque<OperationId>>,
    followers: Mutex<BTreeMap<uuid::Uuid, SyncSender<()>>>,
    /// Creations that run in a device operation, without a journal.
    unjournaled: AtomicUsize,
    /// The journal's file, or this instance's own.
    #[cfg(test)]
    path: Option<PathBuf>,
}

/// A creation that runs in a device operation, until dropped.
pub(in crate::host) struct Creating(Arc<Creations>);

impl Drop for Creating {
    fn drop(&mut self) {
        self.0.unjournaled.fetch_sub(1, Ordering::SeqCst);
    }
}

enum Creation {
    Running {
        request: Box<CreateWorktreeRequest>,
        stage: Option<WorktreeProgressStage>,
        token: CancellationToken,
    },
    Finished {
        report: Box<WorktreeOperationReport>,
        /// No window has begun its setup. An earlier daemon's creation may
        /// have been set up, and its commands are never run twice.
        setup_waits: bool,
    },
}

impl Creation {
    /// One an earlier daemon left, or that needs no setup.
    fn finished(report: WorktreeOperationReport) -> Self {
        Self::Finished {
            report: Box::new(report),
            setup_waits: false,
        }
    }

    /// Whether a window that lists the running and the unsettled is told.
    fn needs_someone(&self) -> bool {
        match self {
            Self::Running { .. } => true,
            Self::Finished { setup_waits, .. } => *setup_waits || self.unsettled(),
        }
    }

    fn progress(&self) -> Progress {
        match self {
            Self::Running { stage, .. } => Progress::Running(*stage),
            Self::Finished { report, .. } => Progress::Finished(report.clone()),
        }
    }

    /// Whether evidence may since have settled how it ended.
    fn unsettled(&self) -> bool {
        matches!(self, Self::Finished { report, .. } if !matches!(
            report.state,
            WorktreeOperationState::Created | WorktreeOperationState::NotCreated
        ))
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn unread(error: impl std::fmt::Display) -> String {
    format!("Couldn't read the journal of worktree creations: {error}")
}

/// Lets go of a complete worktree whose creation was stopped before it could.
/// Git refuses to delete one that is still locked. Any other lock stays.
fn unlock_created(store: &StateStore, report: &mut WorktreeOperationReport) {
    let (WorktreeOperationState::Created, Some(request)) = (report.state, &report.request) else {
        return;
    };
    let Some(WorktreeCreationOutcome::Created { worktree, .. }) = &mut report.outcome else {
        return;
    };
    // The journal doesn't hear of one that is deleted later on.
    if !worktree.lock.locked || !request.destination.exists() {
        return;
    }
    let git = RepositoryService::system("git");
    let cancel = CancellationToken::new();
    let (repository, path) = (&request.repository, &request.destination);
    let unlocked = (|| -> Result<bool, RepositoryError> {
        match git.classify_worktree_lock(store, repository, path, &cancel)? {
            WorktreeLockStatus::Stale(creation) => git
                .unlock_stale_worktree(store, repository, path, creation, &cancel)
                .map(|()| true),
            status => Ok(status == WorktreeLockStatus::Unlocked),
        }
    })();
    match unlocked {
        Ok(true) => worktree.lock = Default::default(),
        Ok(false) => {}
        Err(error) => {
            tracing::warn!(%error, "could not clear the lock an interrupted creation left");
        }
    }
}

impl Creations {
    #[cfg(test)]
    pub(in crate::host) fn at(path: PathBuf) -> Self {
        Self {
            path: Some(path),
            ..Self::default()
        }
    }

    fn path(&self) -> Result<PathBuf, String> {
        #[cfg(test)]
        if let Some(path) = &self.path {
            return Ok(path.clone());
        }
        crate::instance::project_dirs()
            .map(|dirs| dirs.data_dir().join(FILE_NAME))
            .ok_or_else(|| "This computer has no data directory for cagents.".into())
    }

    /// Counts a creation that a device operation runs itself. Caller holds
    /// shared control admission, which orders this before the exclusive
    /// admission that an upgrade or shutdown takes.
    pub(in crate::host) fn begin(self: &Arc<Self>) -> Creating {
        self.unjournaled.fetch_add(1, Ordering::SeqCst);
        Creating(Arc::clone(self))
    }

    pub(in crate::host) fn running(&self) -> bool {
        self.unjournaled.load(Ordering::SeqCst) > 0 || self.journaled_running()
    }

    fn journaled_running(&self) -> bool {
        lock(&self.creations)
            .values()
            .any(|creation| matches!(creation, Creation::Running { .. }))
    }

    /// Opens the journal, settling what an earlier daemon left in it.
    pub(in crate::host) fn open(&self) -> Result<(), String> {
        self.opened(&mut lock(&self.journal)).map(drop)
    }

    /// Settles what an earlier daemon left, if one ever created a worktree
    /// here. Blocks until Git is done with it, which a kill leaves running.
    pub(in crate::host) fn recover(&self) {
        // A journal that isn't there yet is only made by the first creation.
        let recovered = self.path().and_then(|path| match path.try_exists() {
            Ok(false) => Ok(()),
            Ok(true) => self.settle_all(),
            Err(error) => Err(error.to_string()),
        });
        if let Err(error) = recovered {
            tracing::warn!(%error, "interrupted worktree creations were not settled");
        }
    }

    /// Clears a stale creation lock recorded in this daemon's journal for
    /// `path`, if one exists and its owner is proved to be gone. Returns
    /// whether the lock is now cleared.
    pub(in crate::host) fn clear_stale_lock(
        &self,
        repository: &Path,
        path: &Path,
        cancel: &CancellationToken,
    ) -> bool {
        let Ok(journal_path) = self.path() else {
            return false;
        };
        let Ok(true) = journal_path.try_exists() else {
            return false;
        };
        let store = match self.opened(&mut lock(&self.journal)) {
            Ok(store) => store,
            Err(error) => {
                tracing::warn!(
                    %error,
                    "could not open worktree creations journal to check stale lock"
                );
                return false;
            }
        };
        let service = RepositoryService::system("git");
        match service.classify_worktree_lock(store.as_ref(), repository, path, cancel) {
            Ok(WorktreeLockStatus::Unlocked) => true,
            Ok(WorktreeLockStatus::Stale(id)) => {
                // An in-process creation releases its lease to settle before
                // unlocking the worktree itself; leave it alone while it runs.
                if matches!(
                    lock(&self.creations).get(&id),
                    Some(Creation::Running { .. })
                ) {
                    return false;
                }
                match service.unlock_stale_worktree(store.as_ref(), repository, path, id, cancel) {
                    Ok(()) => {
                        if let Some(Creation::Finished { report, .. }) =
                            lock(&self.creations).get_mut(&id)
                            && let Some(WorktreeCreationOutcome::Created { worktree, .. }) =
                                &mut report.outcome
                        {
                            worktree.lock = WorktreeLock::default();
                        }
                        true
                    }
                    Err(error) => {
                        tracing::debug!(
                            %id,
                            path = %path.display(),
                            %error,
                            "could not clear stale worktree creation lock"
                        );
                        false
                    }
                }
            }
            Ok(_) => false,
            Err(error) => {
                tracing::debug!(
                    path = %path.display(),
                    %error,
                    "could not classify worktree creation lock"
                );
                false
            }
        }
    }

    fn settle_all(&self) -> Result<(), String> {
        self.open()?;
        for _ in 0..RECOVERY_TRIES {
            if !lock(&self.creations).values().any(Creation::unsettled) {
                break;
            }
            std::thread::sleep(RECOVERY_WAIT);
            self.settle_again()?;
        }
        Ok(())
    }

    /// Opens the journal and looks again at each creation that isn't settled:
    /// a Git that outlived the daemon that started it may be done since. None
    /// of these runs here and none can start again, so nobody has to wait for
    /// Git: like an interrupted checkout, each is guarded by its own lease and
    /// its unchanged journal entry.
    fn settle_again(&self) -> Result<(), String> {
        let _settling = lock(&self.settling);
        let store = self.opened(&mut lock(&self.journal))?;
        let unsettled: Vec<_> = lock(&self.creations)
            .iter()
            .filter(|(_, creation)| creation.unsettled())
            .map(|(operation, _)| *operation)
            .collect();
        for operation in unsettled {
            let mut found = RepositoryService::system("git")
                .rehydrate_worktree_operation(store.as_ref(), operation)
                .map_err(unread)?;
            if let Some(report) = &mut found {
                unlock_created(&store, report);
            }
            if let Some(creation) = lock(&self.creations).get_mut(&operation)
                && creation.unsettled()
            {
                if let Some(report) = found {
                    *creation = Creation::finished(report);
                } else if let Creation::Finished { report, .. } = creation {
                    // Nothing is done before the journal has it, so one it
                    // doesn't have did nothing.
                    report.state = WorktreeOperationState::NotCreated;
                }
            }
        }
        Ok(())
    }

    fn opened(&self, journal: &mut Option<Arc<StateStore>>) -> Result<Arc<StateStore>, String> {
        if let Some(store) = journal {
            return Ok(Arc::clone(store));
        }
        let boot = crate::model::current_boot_id().map_err(|error| error.to_string())?;
        let store = StateStore::open(self.path()?, boot)
            .map_err(|error| format!("Couldn't open the journal of worktree creations: {error}"))?;
        self.settle(&store)?;
        Ok(Arc::clone(journal.insert(Arc::new(store))))
    }

    /// Caller holds the journal lock and no creation runs.
    fn settle(&self, store: &StateStore) -> Result<(), String> {
        let mut reports = RepositoryService::system("git")
            .rehydrate_worktree_operations(store)
            .map_err(unread)?;
        for report in &mut reports {
            unlock_created(store, report);
        }
        self.adopt(reports);
        Ok(())
    }

    /// Takes what the journal says about every creation it has.
    fn adopt(&self, reports: Vec<WorktreeOperationReport>) {
        let mut creations = lock(&self.creations);
        for report in reports {
            // The journal can't say whether a setup still waits for a window,
            // so what is settled here keeps what it knows.
            if creations
                .get(&report.operation_id)
                .is_none_or(Creation::unsettled)
            {
                creations.insert(report.operation_id, Creation::finished(report));
            }
        }
    }

    /// Lets go of what an interrupted checkout of `target` still holds; see
    /// [`crate::pull_request_checkout::release_interrupted`].
    pub(in crate::host) fn release_interrupted(
        &self,
        target: &crate::pull_request_checkout::CheckoutTarget,
        cancel: &CancellationToken,
    ) -> Result<(), String> {
        // Git may take long over it, and nobody else has to wait: a creation's
        // own lease and its unchanged journal entry guard each one.
        let store = self.opened(&mut lock(&self.journal))?;
        crate::pull_request_checkout::release_interrupted(store.as_ref(), target, cancel)
    }

    /// Starts `request`, or answers how it is going if it already was.
    pub(in crate::host) fn start(
        self: &Arc<Self>,
        request: CreateWorktreeRequest,
        consent: Option<PrWorktreeCreationConsent>,
        issue: Option<Issue>,
    ) -> Result<Progress, String> {
        let mut journal = lock(&self.journal);
        let store = self.opened(&mut journal)?;
        let operation = request.operation_id;
        {
            let creations = lock(&self.creations);
            if let Some(creation) = creations.get(&operation) {
                return Ok(creation.progress());
            }
            if creations
                .values()
                .filter(|creation| matches!(creation, Creation::Running { .. }))
                .count()
                >= MAX_RUNNING
            {
                return Err(format!(
                    "This computer is already creating {MAX_RUNNING} worktrees. Try again once \
                     one of them finishes."
                ));
            }
        }
        let token = CancellationToken::new();
        {
            let mut creations = lock(&self.creations);
            if lock(&self.unheard).contains(&operation) {
                return Err("It arrived too late, so nothing was created.".into());
            }
            creations.insert(
                operation,
                Creation::Running {
                    request: Box::new(request.clone()),
                    stage: None,
                    token: token.clone(),
                },
            );
        }
        let creations = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("cagents-worktree-creation".into())
            .spawn(move || {
                creations.run(&store, &request, consent.as_ref(), issue.as_ref(), &token)
            });
        if let Err(error) = spawned {
            lock(&self.creations).remove(&operation);
            return Err(format!("Couldn't start creating the worktree: {error}"));
        }
        Ok(Progress::Running(None))
    }

    fn run(
        &self,
        store: &StateStore,
        request: &CreateWorktreeRequest,
        consent: Option<&PrWorktreeCreationConsent>,
        issue: Option<&Issue>,
        token: &CancellationToken,
    ) {
        let report = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut report = crate::pull_request_checkout::create_with_progress(
                store, request, consent, GENERATION, token, self,
            );
            if let Some(issue) = issue {
                worktree_creation::link(&mut report, issue);
            }
            report
        }))
        .unwrap_or_else(|_| WorktreeOperationReport {
            operation_id: request.operation_id,
            generation: GENERATION,
            request: Some(request.clone()),
            // The journal still has it as pending, so the next look at the
            // journal settles what it left.
            state: WorktreeOperationState::OutcomeUnknown,
            outcome: None,
            detail: "The creation stopped unexpectedly.".into(),
            created_at_unix_ms: 0,
        });
        let setup_waits = report.state == WorktreeOperationState::Created
            && request
                .setup_intent
                .as_ref()
                .is_some_and(|intent| !intent.skip && intent.plan.is_some());
        lock(&self.creations).insert(
            request.operation_id,
            Creation::Finished {
                report: Box::new(report),
                setup_waits,
            },
        );
        self.tell_followers();
    }

    fn tell_followers(&self) {
        for follower in lock(&self.followers).values() {
            // A full channel already holds a wake.
            let _ = follower.try_send(());
        }
    }

    /// Whether the caller is the first to set up what `operation` created.
    pub(in crate::host) fn take_setup(&self, operation: OperationId) -> bool {
        match lock(&self.creations).get_mut(&operation) {
            Some(Creation::Finished { setup_waits, .. }) => std::mem::take(setup_waits),
            _ => false,
        }
    }

    /// Lists the setup of what `operation` created as waiting again, since the
    /// window that took it left before it could hear which commands to run.
    /// Preparing it once more copies only what is missing.
    pub(in crate::host) fn return_setup(&self, operation: OperationId) {
        if let Some(Creation::Finished { setup_waits, .. }) =
            lock(&self.creations).get_mut(&operation)
        {
            *setup_waits = true;
        }
    }

    /// How `operation` is going. A window that asks about one that isn't here
    /// is told so, and it stays that way.
    fn progress(&self, operation: OperationId) -> Progress {
        let creations = lock(&self.creations);
        if let Some(creation) = creations.get(&operation) {
            return creation.progress();
        }
        let mut unheard = lock(&self.unheard);
        if !unheard.contains(&operation) {
            if unheard.len() >= MAX_UNHEARD {
                unheard.pop_front();
            }
            unheard.push_back(operation);
        }
        Progress::Unknown
    }

    /// Answers once `operation` is past `seen`, has finished, `until` passed
    /// or `cancel` says that nobody waits any more.
    pub(in crate::host) fn follow(
        &self,
        operation: OperationId,
        seen: Option<WorktreeProgressStage>,
        until: Instant,
        cancel: &CancellationToken,
    ) -> Result<Progress, String> {
        self.open()?;
        let (wake, woken) = mpsc::sync_channel(1);
        let _cancelled = cancel.register_signal(wake.clone());
        let id = uuid::Uuid::new_v4();
        lock(&self.followers).insert(id, wake);
        let progress = loop {
            let progress = self.progress(operation);
            let left = until.saturating_duration_since(Instant::now());
            match progress {
                Progress::Running(stage)
                    if stage <= seen && !left.is_zero() && !cancel.is_cancelled() => {}
                progress => break progress,
            }
            let _ = woken.recv_timeout(left);
        };
        lock(&self.followers).remove(&id);
        Ok(progress)
    }

    pub(in crate::host) fn cancel(&self, operation: OperationId) -> Result<Progress, String> {
        self.open()?;
        if let Some(Creation::Running { token, .. }) = lock(&self.creations).get(&operation) {
            token.cancel();
        }
        Ok(self.progress(operation))
    }

    /// The creations that need a window or a person, and with `settled` the
    /// others too, those that need someone first.
    pub(in crate::host) fn operations(&self, settled: bool) -> Result<Vec<Operation>, String> {
        self.settle_again()?;
        let creations = lock(&self.creations);
        let mut listed: Vec<_> = creations
            .values()
            .filter(|creation| settled || creation.needs_someone())
            .collect();
        listed.sort_by_key(|creation| match creation {
            Creation::Running { .. } => (0, 0),
            Creation::Finished { report, .. } => (
                if creation.needs_someone() { 1 } else { 2 },
                report.created_at_unix_ms.saturating_neg(),
            ),
        });
        listed.truncate(MAX_OPERATIONS);
        let mut bytes = 0;
        Ok(listed
            .into_iter()
            .map(|creation| match creation {
                Creation::Running { request, stage, .. } => Operation::Running {
                    request: request.clone(),
                    generation: GENERATION,
                    stage: *stage,
                },
                Creation::Finished {
                    report,
                    setup_waits,
                } => Operation::Finished {
                    report: report.clone(),
                    setup_waits: *setup_waits,
                },
            })
            .take_while(|operation| {
                bytes += serde_json::to_vec(operation).map_or(0, |text| text.len());
                bytes <= MAX_OPERATIONS_BYTES
            })
            .collect())
    }
}

impl WorktreeProgress for Creations {
    fn report(&self, event: WorktreeProgressEvent) {
        if let Some(Creation::Running { stage, .. }) =
            lock(&self.creations).get_mut(&event.operation_id)
        {
            *stage = Some(event.stage);
        }
        self.tell_followers();
    }
}

#[cfg(test)]
impl Creations {
    /// A creation that runs until the returned token is cancelled, which
    /// nothing acts on: a test finishes it with [`Self::finish_for_test`].
    pub(in crate::host) fn run_for_test(
        &self,
        request: CreateWorktreeRequest,
    ) -> CancellationToken {
        let token = CancellationToken::new();
        lock(&self.creations).insert(
            request.operation_id,
            Creation::Running {
                request: Box::new(request),
                stage: None,
                token: token.clone(),
            },
        );
        token
    }

    pub(in crate::host) fn finish_for_test(&self, operation: OperationId) {
        let mut creations = lock(&self.creations);
        let Some(Creation::Running { request, .. }) = creations.remove(&operation) else {
            panic!("no such creation runs");
        };
        creations.insert(
            operation,
            Creation::finished(WorktreeOperationReport {
                operation_id: operation,
                generation: GENERATION,
                request: Some(*request),
                state: WorktreeOperationState::NotCreated,
                outcome: None,
                detail: "Cancelled.".into(),
                created_at_unix_ms: 1,
            }),
        );
        drop(creations);
        self.tell_followers();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repository::{BaseRevision, ValidatedBranchName};

    fn request(branch: &str) -> CreateWorktreeRequest {
        CreateWorktreeRequest {
            repository: "/repository".into(),
            managed_root: "/repository/.worktrees".into(),
            managed_ignore_root: None,
            destination: format!("/repository/.worktrees/{branch}").into(),
            branch: ValidatedBranchName::parse(branch).unwrap(),
            base: BaseRevision::object_id("a".repeat(40)).unwrap(),
            track: false,
            operation_id: OperationId::new(),
            setup_intent: None,
            resolution_warnings: Vec::new(),
            replaces_missing: false,
        }
    }

    #[test]
    fn a_follower_hears_each_stage_and_the_end_without_asking_again() {
        let directory = tempfile::tempdir().unwrap();
        let creations = Creations::at(directory.path().join(FILE_NAME));
        let request = request("feature");
        let operation = request.operation_id;
        let token = creations.run_for_test(request);
        let git = Some(WorktreeProgressStage::RunningGit);
        let follow = |seen| {
            creations
                .follow(
                    operation,
                    seen,
                    Instant::now() + Duration::from_secs(30),
                    &CancellationToken::new(),
                )
                .unwrap()
        };
        std::thread::scope(|scope| {
            let stage = scope.spawn(|| follow(None));
            creations.report(WorktreeProgressEvent {
                operation_id: operation,
                generation: GENERATION,
                stage: WorktreeProgressStage::RunningGit,
            });
            assert_eq!(stage.join().unwrap(), Progress::Running(git));

            let end = scope.spawn(|| follow(git));
            assert_eq!(creations.cancel(operation).unwrap(), Progress::Running(git));
            assert!(token.is_cancelled());
            creations.finish_for_test(operation);
            assert!(matches!(end.join().unwrap(), Progress::Finished(_)));
        });
        assert!(!creations.running());
    }

    #[test]
    fn an_idle_follow_ends_at_its_deadline_and_an_unheard_creation_is_unknown() {
        let directory = tempfile::tempdir().unwrap();
        let creations = Creations::at(directory.path().join(FILE_NAME));
        let request = request("feature");
        let operation = request.operation_id;
        creations.run_for_test(request);
        assert_eq!(
            creations
                .follow(operation, None, Instant::now(), &CancellationToken::new())
                .unwrap(),
            Progress::Running(None)
        );
        assert_eq!(
            creations
                .follow(
                    OperationId::new(),
                    None,
                    Instant::now() + Duration::from_secs(30),
                    &CancellationToken::new(),
                )
                .unwrap(),
            Progress::Unknown
        );
        // Nobody waits for the answer any more.
        let gone = CancellationToken::new();
        gone.cancel();
        let asked = Instant::now();
        creations
            .follow(operation, None, asked + Duration::from_secs(30), &gone)
            .unwrap();
        assert!(asked.elapsed() < Duration::from_secs(20));
        assert!(lock(&creations.followers).is_empty());
    }

    /// A window that was told its request never arrived says that nothing was
    /// created, so the request must not come true later.
    #[test]
    fn a_request_that_arrives_after_its_window_gave_up_starts_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let creations = Arc::new(Creations::at(directory.path().join(FILE_NAME)));
        let late = request("feature");
        assert_eq!(
            creations.cancel(late.operation_id).unwrap(),
            Progress::Unknown
        );
        let refused = creations.start(late, None, None).unwrap_err();
        assert!(refused.contains("too late"), "{refused}");
        assert!(creations.operations(true).unwrap().is_empty());
    }

    #[test]
    fn a_setup_is_handed_to_one_window_and_listed_until_then() {
        let directory = tempfile::tempdir().unwrap();
        let creations = Creations::at(directory.path().join(FILE_NAME));
        let settled = request("settled");
        creations.run_for_test(settled.clone());
        creations.finish_for_test(settled.operation_id);
        let request = request("feature");
        let operation = request.operation_id;
        creations.run_for_test(request);
        creations.finish_for_test(operation);
        let waits = |creations: &Creations| {
            creations
                .operations(false)
                .unwrap()
                .iter()
                .map(|listed| match listed {
                    Operation::Finished {
                        report,
                        setup_waits,
                    } => (report.operation_id, *setup_waits),
                    Operation::Running { .. } => panic!("nothing runs"),
                })
                .collect::<Vec<_>>()
        };
        assert!(waits(&creations).is_empty());
        creations.return_setup(operation);
        assert_eq!(waits(&creations), [(operation, true)]);
        assert!(creations.take_setup(operation));
        assert!(!creations.take_setup(operation));
        assert!(waits(&creations).is_empty());
        // That window left before it heard what to run.
        creations.return_setup(operation);
        assert_eq!(waits(&creations), [(operation, true)]);
        assert!(creations.take_setup(operation));
        assert!(waits(&creations).is_empty());
        assert_eq!(creations.operations(true).unwrap().len(), 2);
    }

    /// Any window's listing reads the journal again while one creation is
    /// unsettled, which must not cost another worktree its setup.
    #[test]
    fn reading_the_journal_again_leaves_a_waiting_setup_waiting() {
        let report = |operation_id, state| WorktreeOperationReport {
            operation_id,
            generation: GENERATION,
            request: None,
            state,
            outcome: None,
            detail: String::new(),
            created_at_unix_ms: 1,
        };
        let creations = Creations::default();
        let (created, unknown) = (OperationId::new(), OperationId::new());
        lock(&creations.creations).extend([
            (
                created,
                Creation::Finished {
                    report: Box::new(report(created, WorktreeOperationState::Created)),
                    setup_waits: true,
                },
            ),
            (
                unknown,
                Creation::finished(report(unknown, WorktreeOperationState::OutcomeUnknown)),
            ),
        ]);
        creations.adopt(vec![
            report(created, WorktreeOperationState::Created),
            report(unknown, WorktreeOperationState::NotCreated),
        ]);
        assert!(creations.take_setup(created));
        assert!(!lock(&creations.creations)[&unknown].unsettled());
    }

    /// The journal couldn't be written, so Git was never run, and no later
    /// reading would find how that ended.
    #[test]
    fn a_creation_the_journal_never_had_was_not_created() {
        let directory = tempfile::tempdir().unwrap();
        let creations = Creations::at(directory.path().join(FILE_NAME));
        let operation = OperationId::new();
        lock(&creations.creations).insert(
            operation,
            Creation::finished(WorktreeOperationReport {
                operation_id: operation,
                generation: GENERATION,
                request: None,
                state: WorktreeOperationState::JournalWriteFailed,
                outcome: None,
                detail: "disk full".into(),
                created_at_unix_ms: 1,
            }),
        );
        // Another creation under way is no reason to wait, and left alone.
        creations.run_for_test(request("running"));
        let left = creations.operations(false).unwrap();
        assert!(matches!(left[..], [Operation::Running { .. }]), "{left:?}");
        let Progress::Finished(report) = creations.progress(operation) else {
            panic!("it finished");
        };
        assert_eq!(report.state, WorktreeOperationState::NotCreated);
        assert_eq!(report.detail, "disk full");
    }

    /// Killed after Git was done, a creation leaves the worktree locked. The
    /// next daemon lets go of it at its start, without being asked anything.
    #[test]
    fn a_worktree_whose_creation_was_killed_is_unlocked_at_the_next_start() {
        use crate::process::{
            CommandSpec, ProcessExecutor, ProcessFailure, ProcessOutput, SystemProcessExecutor,
        };

        /// Ends the creation as it is about to unlock the worktree.
        struct Killed;

        impl ProcessExecutor for Killed {
            fn execute(
                &self,
                command: &CommandSpec,
                token: &CancellationToken,
            ) -> Result<ProcessOutput, ProcessFailure> {
                if command
                    .arguments
                    .windows(2)
                    .any(|pair| pair[0] == "worktree" && pair[1] == "unlock")
                {
                    std::panic::resume_unwind(Box::new("killed"));
                }
                SystemProcessExecutor.execute(command, token)
            }
        }

        let test = std::thread::current();
        let Some(_git) = crate::repository::isolated_git_test(test.name().unwrap()) else {
            return;
        };
        let directory = crate::repository::retained_managed_fixture_directory();
        let root = directory.path().canonicalize().unwrap();
        let repository = root.join("repository");
        let git = |arguments: &[&str]| {
            let output = std::process::Command::new("git")
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.invalid",
                ])
                .arg("-C")
                .arg(&root)
                .args(arguments)
                .output()
                .unwrap();
            assert!(output.status.success(), "{arguments:?}: {output:?}");
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "-q", "-b", "main", "repository"]);
        git(&[
            "-C",
            "repository",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "base",
        ]);
        let head = git(&["-C", "repository", "rev-parse", "HEAD"]);
        let request = CreateWorktreeRequest {
            repository: repository.clone(),
            managed_root: repository.join(".worktrees"),
            destination: repository.join(".worktrees/feature"),
            base: BaseRevision::object_id(head).unwrap(),
            ..request("feature")
        };

        let journal = root.join(FILE_NAME);
        let killed = Creations::at(journal.clone());
        let store = killed.opened(&mut lock(&killed.journal)).unwrap();
        let creating = std::panic::AssertUnwindSafe(|| {
            RepositoryService::new("git", Arc::new(Killed)).create_worktree_journaled(
                store.as_ref(),
                &request,
                GENERATION,
                &CancellationToken::new(),
                &killed,
            )
        });
        std::panic::catch_unwind(creating).unwrap_err();
        drop((store, killed));
        let marker = repository.join(".git/worktrees/feature/locked");
        assert!(marker.is_file());

        let next = Creations::at(journal);
        next.recover();
        assert!(!marker.exists());
        let Progress::Finished(report) = next.progress(request.operation_id) else {
            panic!("it finished");
        };
        assert_eq!(report.state, WorktreeOperationState::Created);
        git(&[
            "-C",
            "repository",
            "worktree",
            "remove",
            ".worktrees/feature",
        ]);
    }

    /// Most daemons never create a worktree for another computer.
    #[test]
    fn a_start_makes_no_journal_where_there_is_none() {
        let directory = tempfile::tempdir().unwrap();
        let journal = directory.path().join(FILE_NAME);
        Creations::at(journal.clone()).recover();
        assert!(!journal.exists());
    }

    #[test]
    fn a_full_computer_refuses_another_creation_before_it_touches_anything() {
        let directory = tempfile::tempdir().unwrap();
        let creations = Arc::new(Creations::at(directory.path().join(FILE_NAME)));
        for number in 0..MAX_RUNNING {
            creations.run_for_test(request(&format!("feature-{number}")));
        }
        let refused = creations
            .start(request("one-more"), None, None)
            .unwrap_err();
        assert!(refused.contains("already creating"), "{refused}");
        assert_eq!(creations.operations(true).unwrap().len(), MAX_RUNNING);
    }

    #[test]
    fn clear_stale_lock_creates_no_database_when_absent() {
        let directory = tempfile::tempdir().unwrap();
        let db_path = directory.path().join(FILE_NAME);
        let creations = Creations::at(db_path.clone());
        assert!(!creations.clear_stale_lock(
            directory.path(),
            &directory.path().join("wt"),
            &CancellationToken::new(),
        ));
        assert!(!db_path.exists());
    }

    #[test]
    fn clear_stale_lock_unlocks_abandoned_creation_and_keeps_active_lease() {
        use crate::process::{
            CommandSpec, ProcessExecutor, ProcessFailure, ProcessFailureKind, ProcessOutput,
            SystemProcessExecutor, process_failure,
        };
        use std::os::fd::AsRawFd;
        use std::process::Command;

        struct FailUnlock;
        impl ProcessExecutor for FailUnlock {
            fn execute(
                &self,
                command: &CommandSpec,
                cancellation: &CancellationToken,
            ) -> Result<ProcessOutput, ProcessFailure> {
                if command
                    .arguments
                    .windows(2)
                    .any(|pair| pair[0] == "worktree" && pair[1] == "unlock")
                {
                    return Err(process_failure(
                        command,
                        ProcessFailureKind::Exit,
                        "simulated crash before unlock",
                        true,
                    ));
                }
                SystemProcessExecutor.execute(command, cancellation)
            }
        }

        let directory = crate::fixture_tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let repo = root.join("repo");
        std::fs::create_dir(&repo).unwrap();
        let git = |args: &[&str]| {
            let mut command = Command::new("git");
            for (name, _) in std::env::vars_os() {
                if name.as_encoded_bytes().starts_with(b"GIT_") {
                    command.env_remove(name);
                }
            }
            let output = command
                .current_dir(&repo)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args([
                    "-c",
                    "user.name=Worktree Creation Test",
                    "-c",
                    "user.email=test@example.invalid",
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "core.hooksPath=/dev/null",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success(), "{args:?}: {output:?}");
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "core.hooksPath", "/dev/null"]);
        std::fs::write(repo.join("tracked.txt"), "base\n").unwrap();
        git(&["add", "tracked.txt"]);
        git(&["commit", "-qm", "initial"]);

        let db_path = root.join(FILE_NAME);
        let boot = crate::model::current_boot_id().unwrap();
        let store = StateStore::open(db_path.clone(), boot).unwrap();
        let managed_root = root.join("worktrees");
        let destination = managed_root.join("feature");
        let op_id = OperationId::new();
        let req = CreateWorktreeRequest {
            repository: repo.clone(),
            managed_root,
            managed_ignore_root: None,
            destination: destination.clone(),
            branch: ValidatedBranchName::parse("feature").unwrap(),
            base: BaseRevision::LocalBranch(ValidatedBranchName::parse("main").unwrap()),
            track: false,
            operation_id: op_id,
            setup_intent: None,
            resolution_warnings: Vec::new(),
            replaces_missing: false,
        };
        let cancel = CancellationToken::new();
        let failing = RepositoryService::new("git", Arc::new(FailUnlock));
        let report = failing.create_worktree_journaled(&store, &req, GENERATION, &cancel, &());
        assert_eq!(report.state, WorktreeOperationState::Created);
        let system = RepositoryService::system("git");
        assert_eq!(
            system
                .classify_worktree_lock(&store, &repo, &destination, &cancel)
                .unwrap(),
            WorktreeLockStatus::Stale(op_id)
        );

        // Hold the operation lease exclusively (simulating a still-running
        // creator or child): clear_stale_lock must leave the worktree locked.
        let lease_path = repo
            .join(".git")
            .join(format!("cagents-operation-{op_id}.lease"));
        let lease_file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lease_path)
            .unwrap();
        // SAFETY: descriptor is open for the duration of the call.
        assert_eq!(
            unsafe { libc::flock(lease_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );

        let creations = Creations::at(db_path);
        creations.open().unwrap();
        assert_eq!(
            system
                .classify_worktree_lock(&store, &repo, &destination, &cancel)
                .unwrap(),
            WorktreeLockStatus::Active
        );
        assert!(!creations.clear_stale_lock(&repo, &destination, &cancel));

        // Once the lease holder exits, an in-process creation that has not
        // finished yet must still keep its lock until it unlocks itself.
        drop(lease_file);
        let finished = lock(&creations.creations).insert(
            op_id,
            Creation::Running {
                request: Box::new(req),
                stage: Some(WorktreeProgressStage::Reconciling),
                token: CancellationToken::new(),
            },
        );
        assert!(!creations.clear_stale_lock(&repo, &destination, &cancel));
        assert_eq!(
            system
                .classify_worktree_lock(&store, &repo, &destination, &cancel)
                .unwrap(),
            WorktreeLockStatus::Stale(op_id)
        );
        lock(&creations.creations).insert(op_id, finished.unwrap());

        // Once no in-process creation is running for op_id, clear_stale_lock
        // unlocks cleanly and clears the lock on the cached Finished report.
        assert!(creations.clear_stale_lock(&repo, &destination, &cancel));
        assert_eq!(
            system
                .classify_worktree_lock(&store, &repo, &destination, &cancel)
                .unwrap(),
            WorktreeLockStatus::Unlocked
        );
        let ops = creations.operations(true).unwrap();
        let cached = ops.iter().find_map(|op| match op {
            Operation::Finished { report, .. } if report.operation_id == op_id => Some(report),
            _ => None,
        });
        let Some(WorktreeCreationOutcome::Created { worktree, .. }) =
            cached.and_then(|report| report.outcome.as_ref())
        else {
            panic!("expected cached Created report for unlocked worktree");
        };
        assert!(!worktree.lock.locked);
    }
}
