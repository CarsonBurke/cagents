//! Worktree creations a window on another computer asked this one for.
//!
//! Each runs on its own thread against a journal of this daemon's, so it
//! outlives the window, its link and a daemon that dies: the next one settles
//! what it left from the evidence in the repository, as an app's own journal
//! is settled when it opens. A daemon upgrade or shutdown is refused while a
//! creation runs, as for a removal.
//!
//! Lock order: `journal`, then `creations`, then `unheard`. The journal lock is held while a
//! creation is admitted and while leftovers are settled, never while one
//! runs, so settling can't touch a journal entry whose creation is under way.

use crate::{
    model::OperationId,
    persistence::StateStore,
    process::CancellationToken,
    repository::{
        CreateWorktreeRequest, PrWorktreeCreationConsent, RepositoryService,
        WorktreeOperationReport, WorktreeOperationState, WorktreeProgress, WorktreeProgressEvent,
        WorktreeProgressStage,
    },
    worktree_creation::{self, Issue, MAX_OPERATIONS, MAX_OPERATIONS_BYTES, Operation, Progress},
    worktree_setup::{SetupPlan, SetupPreparation},
};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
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
    /// The journal's file, or this instance's own.
    #[cfg(test)]
    path: Option<PathBuf>,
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

/// What a window that asks about one creation is told. It opens a worktree it
/// hears was created, so a pull request checkout that is no longer what was
/// reviewed is told as such. Runs Git: the caller holds no lock.
fn answer(store: &StateStore, progress: Progress) -> Result<Progress, String> {
    let Progress::Finished(mut report) = progress else {
        return Ok(progress);
    };
    if report.state == WorktreeOperationState::Created {
        let recorded = RepositoryService::system("git")
            .recorded_worktree_creation(store, report.operation_id)
            .map_err(|error| format!("Couldn't read the journal of worktree creations: {error}"))?;
        match recorded {
            // What is kept here also has what was found after Git finished.
            Some(recorded) if recorded.state == WorktreeOperationState::Created => {}
            Some(recorded) => *report = recorded,
            // Its record goes when its worktree is deleted.
            None => {
                report.state = WorktreeOperationState::OutcomeUnknown;
                report.outcome = None;
                report.detail = "The worktree was deleted since.".into();
            }
        }
    }
    Ok(Progress::Finished(report))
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

    pub(in crate::host) fn running(&self) -> bool {
        lock(&self.creations)
            .values()
            .any(|creation| matches!(creation, Creation::Running { .. }))
    }

    /// Opens the journal, settling what an earlier daemon left in it.
    pub(in crate::host) fn open(&self) -> Result<(), String> {
        self.opened(&mut lock(&self.journal)).map(drop)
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
        let reports = RepositoryService::system("git")
            .rehydrate_worktree_operations(store)
            .map_err(|error| format!("Couldn't read the journal of worktree creations: {error}"))?;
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
                let progress = creation.progress();
                drop(creations);
                drop(journal);
                return answer(&store, progress);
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

    /// Sets up what `operation` created for the first window that asks. The
    /// others are told that it was skipped, and nobody is once the worktree is
    /// no longer what the journal says was created. If that window is
    /// `abandoned` by the end, the setup waits for the next one.
    pub(in crate::host) fn prepare_setup(
        &self,
        operation: OperationId,
        primary: &Path,
        worktree: &Path,
        plan: &SetupPlan,
        abandoned: impl FnOnce() -> bool,
    ) -> Result<SetupPreparation, String> {
        let store = self.opened(&mut lock(&self.journal))?;
        if !self.take_setup(operation) {
            return Ok(SetupPreparation {
                skipped: true,
                ..Default::default()
            });
        }
        // Runs to its end without its window, since half of it would be left
        // for a person to sort out.
        let prepared = worktree_creation::prepare_recorded_setup(
            store.as_ref(),
            operation,
            primary,
            worktree,
            plan,
            &CancellationToken::new(),
        );
        // Only the answer says which commands the window is to run.
        if abandoned() {
            self.return_setup(operation);
        }
        prepared
    }

    /// Whether the caller is the first to set up what `operation` created.
    fn take_setup(&self, operation: OperationId) -> bool {
        match lock(&self.creations).get_mut(&operation) {
            Some(Creation::Finished { setup_waits, .. }) => std::mem::take(setup_waits),
            _ => false,
        }
    }

    /// Lists the setup of what `operation` created as waiting again, since the
    /// window that took it left before it could hear which commands to run.
    /// Preparing it once more copies only what is missing.
    fn return_setup(&self, operation: OperationId) {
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
        let store = self.opened(&mut lock(&self.journal))?;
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
        answer(&store, progress)
    }

    pub(in crate::host) fn cancel(&self, operation: OperationId) -> Result<Progress, String> {
        let store = self.opened(&mut lock(&self.journal))?;
        if let Some(Creation::Running { token, .. }) = lock(&self.creations).get(&operation) {
            token.cancel();
        }
        answer(&store, self.progress(operation))
    }

    /// The creations that need a window or a person, and with `settled` the
    /// others too, those that need someone first.
    pub(in crate::host) fn operations(&self, settled: bool) -> Result<Vec<Operation>, String> {
        {
            let mut journal = lock(&self.journal);
            let store = self.opened(&mut journal)?;
            // Something may have settled since, such as a Git that outlived
            // the daemon that started it.
            if !self.running() && lock(&self.creations).values().any(Creation::unsettled) {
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
    use crate::{
        github::GitHubRepoKey,
        repository::{
            BaseRevision, Oid, PendingOperationStatus, ValidatedBranchName,
            test_fixture::settled_setup_creation_fixture,
        },
    };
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

    /// Records that `request` was created, for a reviewed pull request if
    /// `reviewed`. Nothing is on disk, so that one is no longer as reviewed.
    fn record(store: &StateStore, request: &CreateWorktreeRequest, reviewed: bool) {
        let mut row = settled_setup_creation_fixture(request);
        if reviewed {
            let consent = PrWorktreeCreationConsent::new(
                GitHubRepoKey::new("github.com", None, "o", "r").unwrap(),
                request.branch.clone(),
                Oid::parse("a".repeat(40)).unwrap(),
                "origin".into(),
                false,
            );
            row.payload["pr_checkout"] = serde_json::to_value(consent.unwrap()).unwrap();
        }
        store.begin_operation(&row).unwrap();
        store
            .resolve_operation(row.id, PendingOperationStatus::Applied)
            .unwrap();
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

    /// It may have been committed to since, by the person or an agent. That is
    /// nothing to report, but no window may open it as what was reviewed.
    #[test]
    fn a_window_opens_no_pull_request_checkout_that_changed_since() {
        let directory = tempfile::tempdir().unwrap();
        let creations = Arc::new(Creations::at(directory.path().join(FILE_NAME)));
        let (plain, changed) = (request("plain"), request("changed"));
        let store = creations.opened(&mut lock(&creations.journal)).unwrap();
        record(&store, &plain, false);
        record(&store, &changed, true);
        creations.settle(&store).unwrap();
        assert!(creations.operations(false).unwrap().is_empty());
        assert_eq!(creations.operations(true).unwrap().len(), 2);

        let answers = |request: &CreateWorktreeRequest| {
            let operation = request.operation_id;
            let now = Instant::now();
            [
                creations.start(request.clone(), None, None),
                creations.follow(operation, None, now, &CancellationToken::new()),
                creations.cancel(operation),
            ]
            .map(|progress| match progress.unwrap() {
                Progress::Finished(report) => (report.state, report.outcome.is_some()),
                progress => panic!("it finished: {progress:?}"),
            })
        };
        assert_eq!(
            answers(&plain),
            [(WorktreeOperationState::Created, true); 3]
        );
        assert_eq!(
            answers(&changed),
            [(WorktreeOperationState::OutcomeUnknown, false); 3]
        );
        // Deleting a worktree takes its record, and its folder may be another's.
        store.release_worktree_creation(plain.operation_id).unwrap();
        assert_eq!(
            answers(&plain),
            [(WorktreeOperationState::OutcomeUnknown, false); 3]
        );
    }

    /// The window that made it may be gone, and another asks a while later.
    #[test]
    fn a_waiting_setup_is_prepared_only_in_what_was_created() {
        let directory = tempfile::tempdir().unwrap();
        let creations = Creations::at(directory.path().join(FILE_NAME));
        let store = creations.opened(&mut lock(&creations.journal)).unwrap();
        let (changed, gone) = (request("changed"), request("gone"));
        record(&store, &changed, true);
        record(&store, &gone, false);
        creations.settle(&store).unwrap();
        for (request, reason) in [(&changed, "no longer matches"), (&gone, "deleted since")] {
            let operation = request.operation_id;
            if let Some(Creation::Finished { setup_waits, .. }) =
                lock(&creations.creations).get_mut(&operation)
            {
                *setup_waits = true;
            }
            let plan = SetupPlan {
                copy: Vec::new(),
                commands: vec!["true".into()],
                fingerprint: "b".repeat(64),
            };
            let prepare = |abandoned: bool| {
                let (primary, worktree) = (&request.repository, &request.destination);
                creations.prepare_setup(operation, primary, worktree, &plan, || abandoned)
            };
            // The first window leaves before it hears that, so the next does.
            for abandoned in [true, false] {
                let refused = prepare(abandoned).unwrap_err();
                assert!(refused.contains(reason), "{refused}");
            }
            // One that was told to skip it gives nothing back.
            assert!(prepare(true).unwrap().skipped);
            assert!(prepare(false).unwrap().skipped);
        }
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
}
