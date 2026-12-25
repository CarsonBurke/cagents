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
//! Lock order: `journal`, then `creations`, then `unheard`. The journal lock is held while a
//! creation is admitted and while leftovers are settled, never while one
//! runs, so settling can't touch a journal entry whose creation is under way.
//! Letting go of an interrupted pull request checkout only borrows the store:
//! it takes each creation's own lease first.

use crate::{
    model::OperationId,
    persistence::StateStore,
    process::CancellationToken,
    repository::{
        CreateWorktreeRequest, PrWorktreeCreationConsent, RepositoryService,
        WorktreeCreationOutcome, WorktreeLock, WorktreeLockStatus, WorktreeOperationReport,
        WorktreeOperationState, WorktreeProgress, WorktreeProgressEvent, WorktreeProgressStage,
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
    time::Instant,
};

const FILE_NAME: &str = "worktree-creations.sqlite3";

/// Creations running at once. Each is a checkout, so more would only slow the
/// others down.
const MAX_RUNNING: usize = 8;

/// Far more than the requests a stalled link can still deliver.
const MAX_UNHEARD: usize = 1024;

/// A device creation is never retried under its own identity.
const GENERATION: u64 = 1;

#[derive(Default)]
pub(in crate::host) struct Creations {
    /// Opened by the first request that needs it: most daemons serve none.
    journal: Mutex<Option<Arc<StateStore>>>,
    creations: Mutex<HashMap<OperationId, Creation>>,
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

    /// Settles an existing journal without creating a database when none exists.
    pub(in crate::host) fn settle_existing(&self) -> Result<(), String> {
        if !self.path()?.exists() {
            return Ok(());
        }
        self.open()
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
        if !journal_path.exists() {
            return false;
        }
        let store = match self.opened(&mut lock(&self.journal)) {
            Ok(store) => store,
            Err(error) => {
                tracing::warn!(%error, "could not open worktree creations journal to check stale lock");
                return false;
            }
        };
        let service = RepositoryService::system("git");
        match service.classify_worktree_lock(store.as_ref(), repository, path, cancel) {
            Ok(WorktreeLockStatus::Unlocked) => true,
            Ok(WorktreeLockStatus::Stale(id)) => {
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
        let service = RepositoryService::system("git");
        let mut reports = service
            .rehydrate_worktree_operations(store)
            .map_err(|error| format!("Couldn't read the journal of worktree creations: {error}"))?;
        let cancel = CancellationToken::new();
        for report in &mut reports {
            if report.state != WorktreeOperationState::Created {
                continue;
            }
            let marker = format!("cagents:{}", report.operation_id);
            let Some(request) = &report.request else {
                continue;
            };
            let Some(WorktreeCreationOutcome::Created { worktree, .. }) = &mut report.outcome
            else {
                continue;
            };
            if !worktree.lock.locked || worktree.lock.reason.as_deref() != Some(marker.as_str()) {
                continue;
            }
            match service.unlock_stale_worktree(
                store,
                &request.repository,
                &request.destination,
                report.operation_id,
                &cancel,
            ) {
                Ok(()) => {
                    worktree.lock = WorktreeLock::default();
                }
                Err(error) => {
                    tracing::debug!(
                        operation = %report.operation_id,
                        path = %request.destination.display(),
                        %error,
                        "settled worktree creation lock was kept"
                    );
                }
            }
        }
        self.adopt(reports);
        Ok(())
    }

    /// Takes what the journal says about every creation it has.
    fn adopt(&self, reports: Vec<WorktreeOperationReport>) {
        let mut creations = lock(&self.creations);
        // Nothing is done before the journal has it, so one it doesn't have
        // did nothing.
        for (operation, creation) in creations.iter_mut() {
            if creation.unsettled()
                && !reports
                    .iter()
                    .any(|report| report.operation_id == *operation)
                && let Creation::Finished { report, .. } = creation
            {
                report.state = WorktreeOperationState::NotCreated;
            }
        }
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
        {
            let mut journal = lock(&self.journal);
            let store = self.opened(&mut journal)?;
            // Something may have settled since, such as a Git that outlived
            // the daemon that started it.
            if !self.journaled_running() && lock(&self.creations).values().any(Creation::unsettled)
            {
                self.settle(&store)?;
            }
        }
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
    use std::time::Duration;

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
        assert!(creations.operations(false).unwrap().is_empty());
        let Progress::Finished(report) = creations.progress(operation) else {
            panic!("it finished");
        };
        assert_eq!(report.state, WorktreeOperationState::NotCreated);
        assert_eq!(report.detail, "disk full");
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
    fn settle_existing_creates_no_database_when_absent() {
        let directory = tempfile::tempdir().unwrap();
        let db_path = directory.path().join(FILE_NAME);
        let creations = Creations::at(db_path.clone());
        creations.settle_existing().unwrap();
        assert!(!db_path.exists());
        assert!(!creations.clear_stale_lock(
            directory.path(),
            &directory.path().join("wt"),
            &CancellationToken::new(),
        ));
        assert!(!db_path.exists());
    }

    #[test]
    fn settle_existing_and_clear_stale_lock_unlock_abandoned_creation_but_keep_active_lease() {
        use std::os::fd::AsRawFd;
        use std::process::Command;

        struct FailUnlock;
        impl crate::repository::ProcessExecutor for FailUnlock {
            fn execute(
                &self,
                command: &crate::repository::CommandSpec,
                cancellation: &CancellationToken,
            ) -> Result<crate::repository::ProcessOutput, crate::repository::ProcessFailure>
            {
                if command.arguments.iter().any(|arg| arg == "unlock") {
                    return Err(crate::repository::process_failure(
                        command,
                        crate::repository::ProcessFailureKind::Exit,
                        "simulated crash before unlock",
                        true,
                    ));
                }
                crate::repository::SystemProcessExecutor.execute(command, cancellation)
            }
        }

        let directory = crate::fixture_tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let repo = root.join("repo");
        std::fs::create_dir(&repo).unwrap();
        let git = |args: &[&str]| {
            let mut command = Command::new("git");
            for (name, _) in
                std::env::vars_os().filter(|(name, _)| name.as_encoded_bytes().starts_with(b"GIT_"))
            {
                command.env_remove(name);
            }
            let output = command
                .current_dir(&repo)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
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
        std::fs::write(repo.join("tracked.txt"), "base\n").unwrap();
        git(&["add", "tracked.txt"]);
        git(&["commit", "-qm", "initial"]);

        let db_path = root.join(FILE_NAME);
        let boot = crate::model::current_boot_id().unwrap();
        let store = StateStore::open(db_path.clone(), boot).unwrap();
        let managed_root = root.join("worktrees");
        let destination = managed_root.join("feature");
        let op_id = OperationId::new();
        let create_req = CreateWorktreeRequest {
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
        let report = RepositoryService::new("git", Arc::new(FailUnlock)).create_worktree_journaled(
            &store,
            &create_req,
            GENERATION,
            &cancel,
            &(),
        );
        assert_eq!(report.state, WorktreeOperationState::Created);
        let system = RepositoryService::system("git");
        assert_eq!(
            system
                .classify_worktree_lock(&store, &repo, &destination, &cancel)
                .unwrap(),
            WorktreeLockStatus::Stale(op_id)
        );

        // Hold the operation lease exclusively (simulating a still-running
        // creator or child): settle_existing and clear_stale_lock must leave
        // the worktree locked.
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

        let while_active = Creations::at(db_path.clone());
        while_active.settle_existing().unwrap();
        assert_eq!(
            system
                .classify_worktree_lock(&store, &repo, &destination, &cancel)
                .unwrap(),
            WorktreeLockStatus::Active
        );
        assert!(!while_active.clear_stale_lock(&repo, &destination, &cancel));

        // Once the lease holder exits, clear_stale_lock on the already-open
        // Creations clears the lock cleanly.
        drop(lease_file);
        assert!(while_active.clear_stale_lock(&repo, &destination, &cancel));
        assert_eq!(
            system
                .classify_worktree_lock(&store, &repo, &destination, &cancel)
                .unwrap(),
            WorktreeLockStatus::Unlocked
        );

        // Repeat with a second worktree to verify settle_existing itself
        // unlocks a settled creation on daemon startup.
        let destination2 = root.join("worktrees/feature-2");
        let op_id2 = OperationId::new();
        let create_req2 = CreateWorktreeRequest {
            destination: destination2.clone(),
            branch: ValidatedBranchName::parse("feature-2").unwrap(),
            operation_id: op_id2,
            ..create_req
        };
        let report2 = RepositoryService::new("git", Arc::new(FailUnlock))
            .create_worktree_journaled(&store, &create_req2, GENERATION, &cancel, &());
        assert_eq!(report2.state, WorktreeOperationState::Created);
        assert_eq!(
            system
                .classify_worktree_lock(&store, &repo, &destination2, &cancel)
                .unwrap(),
            WorktreeLockStatus::Stale(op_id2)
        );

        let fresh = Creations::at(db_path);
        fresh.settle_existing().unwrap();
        assert_eq!(
            system
                .classify_worktree_lock(&store, &repo, &destination2, &cancel)
                .unwrap(),
            WorktreeLockStatus::Unlocked
        );
        let ops = fresh.operations(true).unwrap();
        let adopted = ops.iter().find_map(|op| match op {
            Operation::Finished { report, .. } if report.operation_id == op_id2 => Some(report),
            _ => None,
        });
        let Some(WorktreeCreationOutcome::Created { worktree, .. }) =
            adopted.and_then(|report| report.outcome.as_ref())
        else {
            panic!("expected settled Created report for second worktree");
        };
        assert!(!worktree.lock.locked);
    }
}
