//! Local adoption of checkouts named by the shared workspace model.
use super::*;
use crate::workspace_model::{ModelProject, WorkspaceModel};
use std::sync::Weak;

const LOAD_TIMEOUT: Duration = Duration::from_secs(15);
const INITIAL_RETRY: Duration = Duration::from_secs(2);
const MAX_RETRY: Duration = Duration::from_secs(5 * 60);
// At most two worker threads per checkout can remain stranded in kernel I/O.
// The second can reach a remount while the first waits on the original mount.
// Further attempts back off until either thread exits and releases its slot.
const WORKERS_PER_CHECKOUT: usize = 2;
static ACTIVE_READS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(8);

#[derive(Debug, Default)]
pub(super) struct State {
    registry: uuid::Uuid,
    checkouts: HashMap<PathBuf, Checkout>,
    loads: HashMap<ProjectId, PathBuf>,
    aliases: HashMap<PathBuf, (ProjectId, PathBuf)>,
    #[cfg(test)]
    stall_next_read: Option<StalledRead>,
}

#[derive(Debug, Default)]
struct Checkout {
    // Older registries can name a repository only on a channel.
    model: Option<ModelProject>,
    loading: Option<ProjectId>,
    retry: Option<Retry>,
    workers: Vec<Weak<()>>,
}

#[derive(Debug)]
struct Retry {
    reason: String,
    detail: Option<String>,
    delay: Duration,
    due: Instant,
}

impl Checkout {
    fn fail(&mut self, reason: String, detail: Option<String>, now: Instant) {
        let delay = self
            .retry
            .as_ref()
            .map_or(INITIAL_RETRY, |retry| (retry.delay * 2).min(MAX_RETRY));
        self.retry = Some(Retry {
            reason,
            detail,
            delay,
            due: now + delay,
        });
    }

    fn reap_workers(&mut self) {
        self.workers.retain(|worker| worker.strong_count() != 0);
    }
}

impl State {
    /// Whether a project the registry names is still being read, for the first
    /// time or again.
    pub(super) fn is_loading(&self) -> bool {
        !self.loads.is_empty()
    }

    #[cfg(test)]
    pub(super) fn loading_paths(&self) -> impl Iterator<Item = &PathBuf> {
        self.loads.values()
    }

    #[cfg(test)]
    pub(super) fn make_retry_due(&mut self, repository: &Path) {
        self.checkouts
            .get_mut(repository)
            .unwrap()
            .retry
            .as_mut()
            .unwrap()
            .due = Instant::now();
    }

    pub(super) fn retry_deadline(&self) -> Option<Instant> {
        self.checkouts
            .values()
            .filter(|checkout| checkout.loading.is_none())
            .filter_map(|checkout| checkout.retry.as_ref().map(|retry| retry.due))
            .min()
    }

    /// A returning window is the moment a user checks whether a remounted
    /// checkout came back, so it retries every waiting checkout at once
    /// instead of leaving the row stale for up to the backoff cap.
    fn expedite_retries(&mut self, now: Instant) {
        for retry in self
            .checkouts
            .values_mut()
            .filter_map(|checkout| checkout.retry.as_mut())
        {
            retry.due = retry.due.min(now);
        }
    }

    pub(super) fn alias(&self, repository: &Path) -> Option<(ProjectId, &Path)> {
        self.aliases
            .get(repository)
            .map(|(id, path)| (*id, path.as_path()))
    }

    pub(super) fn remember_alias(&mut self, source: PathBuf, id: ProjectId, resolved: &Path) {
        if source != resolved {
            self.aliases.insert(source, (id, resolved.to_path_buf()));
        }
    }

    pub(super) fn reserve_read(&mut self, id: ProjectId) -> Option<CheckoutRead> {
        let checkout = self.checkouts.get_mut(self.loads.get(&id)?)?;
        let worker = Arc::new(());
        checkout.workers.push(Arc::downgrade(&worker));
        Some(CheckoutRead {
            worker,
            deadline: tokio::time::Instant::now() + LOAD_TIMEOUT,
            #[cfg(test)]
            stall: self.stall_next_read.take(),
        })
    }
}

impl Cagents {
    pub(super) fn reconcile_shared_checkout_state(&mut self, model: &WorkspaceModel) {
        let state = &mut self.shared_project_recovery;
        let new_registry = state.registry != model.identity;
        state.registry = model.identity;
        if state.checkouts.is_empty() && state.aliases.is_empty() {
            return;
        }
        let projects: HashMap<_, _> = model
            .projects
            .iter()
            .map(|project| (project.repository.as_path(), project))
            .collect();
        let legacy = std::cell::OnceCell::<HashSet<_>>::new();
        let names_checkout = |repository: &Path| {
            projects.contains_key(repository)
                || legacy
                    .get_or_init(|| {
                        model
                            .channels
                            .iter()
                            .map(|channel| channel.repository.as_path())
                            .collect()
                    })
                    .contains(repository)
        };
        state.aliases.retain(|repository, (id, resolved)| {
            !new_registry
                && names_checkout(repository)
                && self
                    .sidebar_model
                    .project(*id)
                    .is_some_and(|row| row.repository == *resolved)
        });
        let mut cancelled = Vec::new();
        state.checkouts.retain(|repository, checkout| {
            checkout.reap_workers();
            if new_registry
                || self.project_ui.closed.contains(repository)
                || !names_checkout(repository)
                || !same_project(
                    checkout.model.as_ref(),
                    projects.get(repository.as_path()).copied(),
                )
            {
                if let Some(id) = checkout.loading.take() {
                    state.loads.remove(&id);
                    cancelled.push(id);
                }
                checkout.retry = None;
            }
            checkout.loading.is_some() || checkout.retry.is_some() || !checkout.workers.is_empty()
        });
        if self.sidebar_model.unavailable_projects.iter().any(|row| {
            !state
                .checkouts
                .get(&row.repository)
                .is_some_and(|checkout| checkout.retry.is_some())
        }) {
            self.sidebar_model.unavailable_projects.retain(|row| {
                state
                    .checkouts
                    .get(&row.repository)
                    .is_some_and(|checkout| checkout.retry.is_some())
            });
        }
        for id in cancelled {
            self.discard_shared_checkout_load(id);
        }
    }

    pub(super) fn start_shared_checkout(
        &mut self,
        repository: &Path,
        model: Option<&ModelProject>,
        refresh: Option<Instant>,
    ) -> Option<Task<Message>> {
        if crate::device::is_remote() || self.project_ui.closed.contains(repository) {
            return None;
        }
        let state = &mut self.shared_project_recovery;
        let checkout = state.checkouts.entry(repository.to_path_buf()).or_default();
        if checkout.loading.is_some()
            || checkout
                .retry
                .as_ref()
                .is_some_and(|retry| refresh.is_none_or(|now| now < retry.due))
        {
            return None;
        }
        checkout.model = model.cloned();
        checkout.reap_workers();
        if checkout.workers.len() >= WORKERS_PER_CHECKOUT {
            let reason = checkout.retry.as_ref().map_or_else(
                || checkout_timeout(repository, model.map(|p| p.kind)),
                |retry| retry.reason.clone(),
            );
            let detail = checkout
                .retry
                .as_ref()
                .and_then(|retry| retry.detail.clone());
            checkout.fail(reason, detail, refresh.unwrap_or_else(Instant::now));
            self.project_unavailable_checkout(repository);
            return None;
        }
        let id = ProjectId::new();
        checkout.loading = Some(id);
        state.loads.insert(id, repository.to_path_buf());
        // A row already standing in for the checkout says it is trying again.
        self.project_unavailable_checkout(repository);
        // Passive adoption only lists the project. A peer opening a checkout
        // must not start a terminal or switch this window's active workspace.
        Some(self.project_load_task(
            repository.to_path_buf(),
            Some(id),
            false,
            model.map(|p| p.kind),
        ))
    }

    pub(super) fn retry_shared_checkouts(
        &mut self,
        now: Instant,
        regained_focus: bool,
    ) -> Task<Message> {
        if regained_focus {
            self.shared_project_recovery.expedite_retries(now);
        }
        let due = self
            .shared_project_recovery
            .checkouts
            .iter()
            .filter_map(|(path, checkout)| {
                if checkout.loading.is_some() || checkout.retry.as_ref()?.due > now {
                    return None;
                }
                Some((path.clone(), checkout.model.clone()))
            })
            .collect::<Vec<_>>();
        Task::batch(due.into_iter().filter_map(|(repository, model)| {
            if self.project_for_repository(&repository).is_some() {
                self.forget_shared_checkout(&repository);
                None
            } else {
                self.start_shared_checkout(&repository, model.as_ref(), Some(now))
            }
        }))
    }

    /// Reads a waiting checkout again now, for the row's Try again: the
    /// person has just fixed the mount, and its backoff could otherwise
    /// leave the row stale for minutes.
    pub(super) fn retry_shared_checkout(&mut self, repository: &Path) -> Task<Message> {
        let now = Instant::now();
        let Some(checkout) = self.shared_project_recovery.checkouts.get_mut(repository) else {
            return Task::none();
        };
        let Some(retry) = checkout
            .retry
            .as_mut()
            .filter(|_| checkout.loading.is_none())
        else {
            return Task::none();
        };
        // Reads stuck in the kernel hold every slot: another would be
        // refused, and counted as a failure, putting the next retry further
        // off. Say why nothing happens instead.
        checkout.workers.retain(|worker| worker.strong_count() != 0);
        if checkout.workers.len() >= WORKERS_PER_CHECKOUT {
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                format!(
                    "Earlier reads of {} haven’t finished, so it can’t be read again yet.",
                    crate::workspace_model::primary_checkout(repository).display()
                ),
            ));
            return Task::none();
        }
        retry.due = retry.due.min(now);
        let model = checkout.model.clone();
        if self.project_for_repository(repository).is_some() {
            self.forget_shared_checkout(repository);
            return Task::none();
        }
        self.start_shared_checkout(repository, model.as_ref(), Some(now))
            .unwrap_or_else(Task::none)
    }

    pub(super) fn forget_shared_checkout(&mut self, repository: &Path) {
        let state = &mut self.shared_project_recovery;
        state.aliases.remove(repository);
        if let Some(checkout) = state.checkouts.get_mut(repository) {
            let loading = checkout.loading.take();
            checkout.retry = None;
            checkout.reap_workers();
            if checkout.workers.is_empty() {
                state.checkouts.remove(repository);
            }
            if let Some(id) = loading {
                state.loads.remove(&id);
                self.discard_shared_checkout_load(id);
            }
            self.project_unavailable_checkout(repository);
        }
    }

    pub(super) fn finish_shared_checkout(
        &mut self,
        id: ProjectId,
        result: &Result<Box<LoadedRepository>, repository_load::RepositoryLoadError>,
    ) -> Result<Option<PathBuf>, ()> {
        let state = &mut self.shared_project_recovery;
        let Some(repository) = state.loads.remove(&id) else {
            return Ok(None);
        };
        let checkout = state
            .checkouts
            .get_mut(&repository)
            .expect("shared load's checkout");
        checkout.loading = None;
        let closed = self.project_ui.closed.contains(&repository)
            || result
                .as_ref()
                .is_ok_and(|loaded| self.project_ui.closed.contains(&loaded.project.repository));
        if !closed && let Err(error) = result {
            checkout.fail(error.summary.clone(), error.cause.clone(), Instant::now());
        } else {
            checkout.retry = None;
            checkout.reap_workers();
            if checkout.workers.is_empty() {
                state.checkouts.remove(&repository);
            }
        }
        self.project_unavailable_checkout(&repository);
        if closed || result.is_err() {
            self.discard_shared_checkout_load(id);
            return Err(());
        }
        Ok(Some(repository))
    }

    fn discard_shared_checkout_load(&mut self, id: ProjectId) {
        self.teardown_project_runtime(id);
        self.sync_review_request_tracking();
    }

    fn project_unavailable_checkout(&mut self, repository: &Path) {
        let row = self
            .shared_project_recovery
            .checkouts
            .get(repository)
            .and_then(|checkout| {
                let retry = checkout.retry.as_ref()?;
                Some(sidebar::UnavailableProject {
                    name: checkout.model.as_ref().map_or_else(
                        || crate::workspace_model::repository_display_name(repository, None),
                        |project| project.name.clone(),
                    ),
                    repository: repository.to_path_buf(),
                    reason: retry.reason.clone(),
                    detail: retry.detail.clone(),
                    reloading: checkout.loading.is_some(),
                })
            });
        let rows = &mut self.sidebar_model.unavailable_projects;
        match (
            rows.binary_search_by(|row| row.repository.as_path().cmp(repository)),
            row,
        ) {
            (Ok(index), Some(row)) if rows[index] != row => rows[index] = row,
            (Err(index), Some(row)) => rows.insert(index, row),
            (Ok(index), None) => {
                rows.remove(index);
            }
            _ => {}
        }
        if !rows.is_empty() && matches!(self.sidebar_model.data_state, SidebarDataState::Error(_)) {
            self.sidebar_model.data_state = SidebarDataState::Ready;
        }
    }
}

/// Whether a model entry still describes the checkout a read started for.
/// A reorder elsewhere changes only the ordinal, which neither the read nor
/// the unavailable row uses, so it keeps the read and its backoff.
fn same_project(held: Option<&ModelProject>, current: Option<&ModelProject>) -> bool {
    match (held, current) {
        (Some(held), Some(current)) => held.name == current.name && held.kind == current.kind,
        (held, current) => held.is_none() && current.is_none(),
    }
}

fn checkout_timeout(path: &Path, kind: Option<ProjectKind>) -> String {
    let (location, subject) = project_read_location(path, kind);
    format!("Timed out reading the {subject} at {}", location.display())
}

pub(super) struct CheckoutRead {
    worker: Arc<()>,
    deadline: tokio::time::Instant,
    #[cfg(test)]
    stall: Option<StalledRead>,
}

#[cfg(test)]
#[derive(Debug)]
struct StalledRead {
    started: tokio::sync::oneshot::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
    finished: tokio::sync::oneshot::Sender<()>,
}

impl CheckoutRead {
    pub(super) async fn run<T: Send + 'static, E: From<String> + Send + 'static>(
        self,
        path: PathBuf,
        kind: Option<ProjectKind>,
        cancellation: CancellationToken,
        read: impl FnOnce() -> Result<T, E> + Send + 'static,
    ) -> Result<T, E> {
        self.run_with_admission(&ACTIVE_READS, path, kind, cancellation, read)
            .await
    }

    async fn run_with_admission<T: Send + 'static, E: From<String> + Send + 'static>(
        self,
        admission: &tokio::sync::Semaphore,
        path: PathBuf,
        kind: Option<ProjectKind>,
        cancellation: CancellationToken,
        read: impl FnOnce() -> Result<T, E> + Send + 'static,
    ) -> Result<T, E> {
        let Self {
            worker,
            deadline,
            #[cfg(test)]
            stall,
        } = self;
        // One deadline covers the entire request, including time in the queue.
        // On timeout, release admission even if the filesystem thread is stuck.
        let deadline = tokio::time::sleep_until(deadline);
        tokio::pin!(deadline);
        let _active = tokio::select! {
            biased;
            () = &mut deadline => {
                cancellation.cancel();
                let (location, subject) = project_read_location(&path, kind);
                return Err(format!("Could not start reading the {subject} at {} in time", location.display()).into());
            }
            permit = admission.acquire() => permit.expect("checkout admission is never closed"),
        };
        if cancellation.is_cancelled() {
            return Err("The project read was cancelled".to_owned().into());
        }
        // A stuck filesystem syscall can't be cancelled in-process. Keep it off
        // Tokio's blocking pool and retain its slot until the thread really exits.
        let (send, receive) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name("shared-checkout".into())
            .spawn(move || {
                #[cfg(test)]
                let finished = stall.map(|stall| {
                    let _ = stall.started.send(());
                    let _ = stall.release.recv();
                    stall.finished
                });
                let result = read();
                drop(worker);
                #[cfg(test)]
                if let Some(finished) = finished {
                    let _ = finished.send(());
                }
                let _ = send.send(result);
            })
            .map_err(|error| {
                tracing::debug!(%error, "Project reader could not start");
                let (location, subject) = project_read_location(&path, kind);
                E::from(format!(
                    "Could not start reading the {subject} at {}",
                    location.display()
                ))
            })?;
        tokio::select! {
            biased;
            () = &mut deadline => {
                cancellation.cancel();
                Err(checkout_timeout(&path, kind).into())
            }
            result = receive => result.map_err(|_| E::from("The project reader stopped unexpectedly".to_owned()))?,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cosmic::iced::futures::StreamExt;

    fn shared_folder() -> (tempfile::TempDir, PathBuf, Cagents) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().canonicalize().unwrap();
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.workspace_model.identity = uuid::Uuid::new_v4();
        app.workspace_model.projects.push(ModelProject {
            repository: path.clone(),
            name: "Shared folder".into(),
            kind: ProjectKind::Folder,
            ordinal: 1,
        });
        app.refresh_ui.focused = true;
        (directory, path, app)
    }

    struct StalledWorker {
        started: tokio::sync::oneshot::Receiver<()>,
        release: std::sync::mpsc::Sender<()>,
        finished: tokio::sync::oneshot::Receiver<()>,
    }

    fn stall_next(app: &mut Cagents) -> StalledWorker {
        let (started, entered) = tokio::sync::oneshot::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        let (finished, exited) = tokio::sync::oneshot::channel();
        app.shared_project_recovery.stall_next_read = Some(StalledRead {
            started,
            release: blocked,
            finished,
        });
        StalledWorker {
            started: entered,
            release,
            finished: exited,
        }
    }

    async fn timed_out_read(
        task: Task<Message>,
        started: tokio::sync::oneshot::Receiver<()>,
    ) -> Message {
        // Pause only after the worker is admitted. Other tests can run their
        // reads on the same semaphore in real time.
        let (message, ()) = tokio::join!(repository_result(task), async {
            started.await.expect("checkout worker entered its stall");
            tokio::time::pause();
        });
        tokio::time::resume();
        message
    }

    async fn repository_result(task: Task<Message>) -> Message {
        let mut stream =
            cosmic::iced::runtime::task::into_stream(task).expect("checkout read task");
        while let Some(action) = stream.next().await {
            if let cosmic::iced::runtime::Action::Output(cosmic::Action::App(
                message @ Message::RepositoryLoaded { .. },
            )) = action
            {
                return message;
            }
        }
        panic!("checkout read finished without an outcome");
    }

    fn apply_timeout(app: &mut Cagents, path: &Path, message: Message) -> ProjectId {
        let Message::RepositoryLoaded {
            project_id,
            result: Err(ref reason),
            ..
        } = message
        else {
            panic!("the shared checkout read should time out");
        };
        assert_eq!(
            &reason.summary,
            &format!("Timed out reading the folder at {}", path.display())
        );
        assert!(app.refresh_ui.projects[&project_id].is_cancelled());
        drop(app.update(message));
        assert!(!app.repository_load.generations.contains_key(&project_id));
        assert!(!app.refresh_ui.projects.contains_key(&project_id));
        assert!(
            !app.repository_load
                .github_availability
                .contains_key(&project_id)
        );
        assert!(
            !app.shared_project_recovery
                .loading_paths()
                .any(|loading| loading == path)
        );
        assert!(app.shared_project_recovery.retry_deadline().is_some());
        assert_eq!(app.sidebar_model.unavailable_projects[0].repository, path);
        project_id
    }

    #[tokio::test]
    async fn adoption_timeout_releases_its_generation_and_the_next_tick_recovers() {
        let (_directory, path, mut app) = shared_folder();
        let StalledWorker {
            started,
            release,
            finished,
        } = stall_next(&mut app);
        let message = timed_out_read(app.reconcile_workspace_model(), started).await;
        let expired = apply_timeout(&mut app, &path, message);
        assert!(app.sidebar_model.projects.is_empty());

        app.shared_project_recovery.make_retry_due(&path);
        let loaded =
            repository_result(app.update(Message::RefreshUi(refresh_ui::Action::Tick))).await;
        drop(app.update(loaded));
        let installed = app
            .project_for_repository(&path)
            .expect("the replacement read adopts the folder");
        assert_ne!(installed, expired);
        assert!(app.sidebar_model.unavailable_projects.is_empty());
        assert!(app.shared_project_recovery.retry_deadline().is_none());

        release.send(()).unwrap();
        finished.await.unwrap();
        assert_eq!(app.project_for_repository(&path), Some(installed));
    }

    #[tokio::test]
    async fn a_third_reader_waits_until_one_of_two_stranded_workers_exits() {
        let (_directory, path, mut app) = shared_folder();
        let first = stall_next(&mut app);
        let timed_out = timed_out_read(app.reconcile_workspace_model(), first.started).await;
        apply_timeout(&mut app, &path, timed_out);

        let second = stall_next(&mut app);
        app.shared_project_recovery.make_retry_due(&path);
        let timed_out = timed_out_read(
            app.update(Message::RefreshUi(refresh_ui::Action::Tick)),
            second.started,
        )
        .await;
        apply_timeout(&mut app, &path, timed_out);
        assert_eq!(
            app.shared_project_recovery.checkouts[&path].workers.len(),
            2
        );

        app.shared_project_recovery.make_retry_due(&path);
        let attempts = app.repository_load.sequence;
        drop(app.update(Message::RefreshUi(refresh_ui::Action::Tick)));
        assert_eq!(app.repository_load.sequence, attempts);
        assert!(app.shared_project_recovery.retry_deadline().unwrap() > Instant::now());

        first.release.send(()).unwrap();
        first.finished.await.unwrap();
        app.shared_project_recovery.make_retry_due(&path);
        let loaded =
            repository_result(app.update(Message::RefreshUi(refresh_ui::Action::Tick))).await;
        drop(app.update(loaded));
        assert_eq!(app.repository_load.sequence, attempts + 1);
        assert!(app.project_for_repository(&path).is_some());

        second.release.send(()).unwrap();
        second.finished.await.unwrap();
    }

    #[test]
    fn a_retry_that_cannot_start_names_the_project_by_its_folder() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let repository = PathBuf::from("/mnt/tools/.git");
        let stuck = [Arc::new(()), Arc::new(())];
        let mut checkout = Checkout {
            workers: stuck.iter().map(Arc::downgrade).collect(),
            ..Checkout::default()
        };
        checkout.fail("Timed out".into(), None, Instant::now());
        app.shared_project_recovery
            .checkouts
            .insert(repository.clone(), checkout);

        drop(app.retry_shared_checkout(&repository));
        assert_eq!(
            app.status.as_ref().unwrap().message,
            "Earlier reads of /mnt/tools haven’t finished, so it can’t be read again yet."
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_submission_deadline_includes_time_waiting_for_admission() {
        let started_at = tokio::time::Instant::now();
        let request = CheckoutRead {
            worker: Arc::new(()),
            deadline: started_at + LOAD_TIMEOUT,
            stall: None,
        };
        let admission = tokio::sync::Semaphore::new(0);
        let cancellation = CancellationToken::default();
        tokio::time::advance(Duration::from_secs(10)).await;
        let result = request
            .run_with_admission::<(), String>(
                &admission,
                "/mnt/checkout/.git".into(),
                Some(ProjectKind::Git),
                cancellation.clone(),
                || {
                    panic!("an expired queued read must not start a worker");
                },
            )
            .await;
        assert_eq!(
            result.unwrap_err(),
            "Could not start reading the checkout at /mnt/checkout in time"
        );
        let elapsed = tokio::time::Instant::now() - started_at;
        assert!((LOAD_TIMEOUT..LOAD_TIMEOUT + Duration::from_secs(1)).contains(&elapsed));
        assert!(cancellation.is_cancelled());
    }

    /// Every kind of project says a missing path the same way, so a local
    /// row and a shared one cannot word one failure two ways (#7465).
    #[test]
    fn a_missing_path_is_a_missing_folder_for_every_kind_of_project() {
        let fixture = tempfile::tempdir().unwrap();
        let folder = fixture.path().join("missing");
        let git = folder.join(".git");
        for (path, kind) in [
            (&git, Some(ProjectKind::Git)),
            (&folder, Some(ProjectKind::Folder)),
            (&git, None),
        ] {
            assert_eq!(
                project_path_error(path, kind, std::io::ErrorKind::NotFound.into()),
                format!(
                    "{} isn't there. If it's on another drive, connect the drive, then try again.",
                    folder.display()
                ),
                "{kind:?}"
            );
        }
    }

    #[test]
    fn missing_git_metadata_does_not_report_an_existing_checkout_as_missing() {
        let checkout = tempfile::tempdir().unwrap();
        let git = checkout.path().join(".git");
        assert_eq!(
            project_path_error(
                &git,
                Some(ProjectKind::Git),
                git.canonicalize().unwrap_err()
            ),
            format!(
                "Git couldn't read the project at {}. Run git status there in a terminal to see why.",
                checkout.path().display()
            )
        );
    }

    #[test]
    fn a_git_path_error_names_the_checkout_and_explains_permission_denied() {
        assert_eq!(
            project_path_error(
                Path::new("/mnt/tools/.git"),
                Some(ProjectKind::Git),
                std::io::ErrorKind::PermissionDenied.into()
            ),
            "Your account isn't allowed to read /mnt/tools. Change its permissions, then try again."
        );
    }

    #[test]
    fn retries_back_off_per_checkout_and_obey_the_cap() {
        let now = Instant::now();
        let mut first = Checkout::default();
        let mut second = Checkout::default();
        first.fail("first".into(), None, now);
        let retry = first.retry.as_ref().unwrap();
        assert_eq!(retry.due, now + INITIAL_RETRY);
        let due = retry.due;
        first.fail("still first".into(), None, due);
        assert_eq!(first.retry.as_ref().unwrap().due, due + INITIAL_RETRY * 2);
        second.fail("second".into(), None, due);
        assert_eq!(second.retry.unwrap().due, due + INITIAL_RETRY);
        for _ in 0..16 {
            first.fail("still first".into(), None, now);
        }
        assert_eq!(first.retry.unwrap().due, now + MAX_RETRY);
    }
}
