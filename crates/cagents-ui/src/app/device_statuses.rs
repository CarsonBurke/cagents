//! The changes and commits a device's checkouts hold, which their rows in the
//! sidebar show as a local window's do.

use super::*;
use crate::device_service::ReadFailure;
use crate::repository::RepositoryRequest;

/// A project's checkouts rest this many times as long as the device took to
/// read them, so a large repository doesn't keep the device busy.
const REST: u32 = 20;

/// How long a device that predates the request isn't asked again, unless
/// someone refreshes a project or another cagents may run there by now.
const OUTDATED_FOR: Duration = Duration::from_secs(10 * 60);

#[derive(Default)]
pub(super) struct State {
    projects: HashMap<ProjectId, Read>,
    /// The checkouts a project's last read didn't get to. The next begins
    /// with them, so no checkout of a large project is always left out.
    left_out: HashMap<ProjectId, HashSet<PathBuf>>,
    /// When the device last said that it predates the request, while it is
    /// left alone for that.
    outdated: Option<Instant>,
    /// Whether that was the last thing it answered, which its coming back
    /// alone doesn't change.
    too_old: bool,
}

#[derive(Clone, Copy)]
enum Read {
    /// Asked for at this time, and not answered yet.
    Asked(Instant),
    /// Not asked for again before this time.
    Rests(Instant),
}

/// How a read of a project's checkouts ended.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ended {
    /// The device answered or refused.
    Settled,
    /// The device's service ran out of time, or was stopping.
    Unserved,
    /// The device predates the request.
    Outdated,
    /// The connection was lost before an answer came.
    CutOff,
}

impl Ended {
    fn of<T>(result: &Result<T, ReadFailure>) -> Self {
        match result {
            Err(ReadFailure::Disconnected { .. }) => Self::CutOff,
            Err(ReadFailure::Unserved { .. }) => Self::Unserved,
            Err(ReadFailure::Failed(error)) if cagents_source_control::predates_request(error) => {
                Self::Outdated
            }
            _ => Self::Settled,
        }
    }
}

impl State {
    /// Drops what a project that left the window was asked for.
    pub(super) fn forget(&mut self, project_id: ProjectId) {
        self.projects.remove(&project_id);
        self.left_out.remove(&project_id);
    }

    /// Ends a project's rest, since what it holds is known to have changed.
    pub(super) fn wake(&mut self, project_id: ProjectId) {
        if let Some(Read::Rests(_)) = self.projects.get(&project_id) {
            self.projects.remove(&project_id);
        }
    }

    /// `checkouts` in the order they are to be read.
    fn ordered(&self, project_id: ProjectId, mut checkouts: Vec<PathBuf>) -> Vec<PathBuf> {
        if let Some(left_out) = self.left_out.get(&project_id) {
            checkouts.sort_by_key(|checkout| !left_out.contains(checkout));
        }
        checkouts
    }

    /// Whether a project's checkouts are read now, and remembers that they
    /// are. `asked` is a read someone asked for, which doesn't wait.
    fn starts(&mut self, project_id: ProjectId, asked: bool, now: Instant) -> bool {
        let waits = match self.projects.get(&project_id) {
            Some(Read::Asked(_)) => true,
            Some(Read::Rests(until)) => !asked && now < *until,
            None => false,
        };
        let outdated = !asked
            && self
                .outdated
                .is_some_and(|at| now.saturating_duration_since(at) < OUTDATED_FOR);
        if waits || outdated {
            return false;
        }
        self.projects.insert(project_id, Read::Asked(now));
        true
    }

    fn finished(&mut self, project_id: ProjectId, ended: Ended, now: Instant) {
        if ended == Ended::CutOff {
            // How long it took says nothing of how large the project is, so
            // it doesn't rest: its next listing asks again.
            self.projects.remove(&project_id);
            return;
        }
        if let Some(read) = self.projects.get_mut(&project_id)
            && let Read::Asked(at) = *read
        {
            *read = Read::Rests(now + now.saturating_duration_since(at) * REST);
        }
        // Without an answer, what is known of its version still holds.
        if ended != Ended::Unserved {
            self.too_old = ended == Ended::Outdated;
            self.outdated = self.too_old.then_some(now);
        }
    }

    /// The device's service may be another one than before, so what it was
    /// too old to answer is asked again at each project's next listing.
    pub(super) fn answers_anew(&mut self) {
        self.outdated = None;
    }

    /// Whether a project's checkouts are being read, for tests.
    #[cfg(test)]
    pub(super) fn reading(&self, project_id: ProjectId) -> bool {
        matches!(self.projects.get(&project_id), Some(Read::Asked(_)))
    }
}

impl Cagents {
    /// Asks the device what a project's checkouts hold, unless it is being
    /// asked already or was a moment ago.
    pub(super) fn read_device_statuses(
        &mut self,
        project_id: ProjectId,
        asked: bool,
    ) -> Task<Message> {
        let Some(project) = self.sidebar_model.project(project_id) else {
            return Task::none();
        };
        if project.kind != ProjectKind::Git || project.worktrees.is_empty() {
            return Task::none();
        }
        let request = RepositoryRequest::Statuses {
            worktree: project.primary_worktree().to_path_buf(),
            checkouts: self.device_ui.statuses.ordered(
                project_id,
                project
                    .worktrees
                    .iter()
                    .map(|row| row.path.clone())
                    .collect(),
            ),
        };
        if !self
            .device_ui
            .statuses
            .starts(project_id, asked, Instant::now())
        {
            return Task::none();
        }
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                cagents_source_control::answer_repository_read(
                    request,
                    &CancellationToken::default(),
                )
                .and_then(|reply| reply.into_statuses().map_err(ReadFailure::from))
            })
            .await
            .unwrap_or_else(|error| Err(ReadFailure::Failed(error.to_string())));
            Message::DeviceStatusesRead { project_id, result }
        })
    }

    /// Asks this window's device what every project's checkouts hold, once
    /// `updated` from this window, if the cagents it had was too old to say.
    /// Any other update changes nothing about what the rows show, and reading
    /// every checkout at once is a lot to ask.
    pub(super) fn device_updated_statuses(&mut self, updated: &str) -> Task<Message> {
        if self.sidebar_model.device.as_deref() != Some(updated)
            || !std::mem::take(&mut self.device_ui.statuses.too_old)
        {
            return Task::none();
        }
        self.device_ui.statuses.answers_anew();
        let projects: Vec<ProjectId> = self
            .sidebar_model
            .projects
            .iter()
            .map(|project| project.id)
            .collect();
        Task::batch(
            projects
                .into_iter()
                .map(|project_id| self.read_device_statuses(project_id, false)),
        )
    }

    /// Shows what the device's checkouts hold on their rows. A read that
    /// failed leaves them as they are: the project's own read says when the
    /// device can't be reached.
    pub(super) fn device_statuses_read(
        &mut self,
        project_id: ProjectId,
        result: Result<Vec<(PathBuf, StatusSnapshot)>, ReadFailure>,
    ) {
        self.device_ui
            .statuses
            .finished(project_id, Ended::of(&result), Instant::now());
        let statuses = match result {
            Ok(statuses) => statuses,
            Err(error) => {
                tracing::debug!(%error, "a device's checkouts weren't read");
                return;
            }
        };
        // The Changes panel reads its own checkout sooner and in full.
        let panel = self
            .sidebar_model
            .source_control
            .as_ref()
            .filter(|source| {
                source.key.project_id == project_id && source.source_snapshot().is_some()
            })
            .map(|source| source.key.canonical_path.clone());
        let Some(index) = self
            .sidebar_model
            .projects
            .iter()
            .position(|project| project.id == project_id)
        else {
            return;
        };
        let mut left_out: HashSet<PathBuf> = self.sidebar_model.projects[index]
            .worktrees
            .iter()
            .map(|row| row.path.clone())
            .collect();
        for (path, _) in &statuses {
            left_out.remove(path);
        }
        self.device_ui
            .statuses
            .left_out
            .insert(project_id, left_out);
        for (path, status) in statuses {
            if panel.as_ref() == Some(&path) {
                continue;
            }
            // Only a row that changes is touched, so the sidebar is drawn
            // again only for one.
            let changed = self.sidebar_model.projects[index]
                .worktrees
                .iter()
                .position(|row| row.path == path && !row.shows_status(&status));
            if let Some(row) = changed {
                self.sidebar_model.projects[index].worktrees[row].apply_status(&status);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slow_device_rests_between_reads_unless_someone_asks() {
        let mut state = State::default();
        let project = ProjectId::new();
        let start = Instant::now();
        let after = |seconds| start + Duration::from_secs(seconds);
        assert!(state.starts(project, false, start));
        assert!(!state.starts(project, true, after(1)), "still being read");
        state.finished(project, Ended::Settled, after(2));
        assert!(!state.starts(project, false, after(41)));
        assert!(state.starts(project, true, after(3)));
        state.finished(project, Ended::Settled, after(4));
        assert!(state.starts(project, false, after(24)));
    }

    #[test]
    fn a_checkout_the_last_read_did_not_get_to_is_read_first() {
        let mut state = State::default();
        let project = ProjectId::new();
        let checkouts = || ["/a", "/b", "/c"].map(PathBuf::from).to_vec();
        assert_eq!(state.ordered(project, checkouts()), checkouts());
        state
            .left_out
            .insert(project, HashSet::from([PathBuf::from("/c")]));
        assert_eq!(
            state.ordered(project, checkouts()),
            ["/c", "/a", "/b"].map(PathBuf::from)
        );
    }

    #[test]
    fn a_checkout_that_changed_branch_ends_the_rest_but_not_a_read() {
        let mut state = State::default();
        let project = ProjectId::new();
        let start = Instant::now();
        assert!(state.starts(project, false, start));
        state.wake(project);
        assert!(!state.starts(project, false, start), "still being read");
        state.finished(project, Ended::Settled, start + Duration::from_secs(5));
        state.wake(project);
        assert!(state.starts(project, false, start + Duration::from_secs(6)));
    }

    #[test]
    fn a_device_too_old_to_answer_is_left_alone_for_a_while() {
        let mut state = State::default();
        let (one, other) = (ProjectId::new(), ProjectId::new());
        let start = Instant::now();
        assert!(state.starts(one, false, start));
        state.finished(one, Ended::Outdated, start);
        assert!(!state.starts(other, false, start + Duration::from_secs(60)));
        assert!(state.starts(other, true, start + Duration::from_secs(60)));
        assert!(state.starts(one, false, start + OUTDATED_FOR));
    }

    /// Its update ends with its service stopping, and it may be noticed to
    /// answer again before the update is said to have finished. Neither is an
    /// answer about its version.
    #[test]
    fn only_an_answer_ends_a_device_being_too_old() {
        let mut state = State::default();
        let project = ProjectId::new();
        let now = Instant::now();
        let read = |state: &mut State, ended| {
            state.wake(project);
            assert!(state.starts(project, true, now));
            state.finished(project, ended, now);
        };
        read(&mut state, Ended::Outdated);
        for unanswered in [Ended::Unserved, Ended::CutOff] {
            read(&mut state, unanswered);
            assert!(state.too_old && state.outdated.is_some());
        }
        state.answers_anew();
        assert!(state.too_old && state.outdated.is_none());
        read(&mut state, Ended::Settled);
        assert!(!state.too_old);
    }

    /// The device's service answering again may be a newer one, however it
    /// came to be updated, so it isn't left alone for the rest of the time.
    #[test]
    fn a_device_that_answers_anew_is_asked_what_it_was_too_old_for() {
        let (mut app, project_id) = listed();
        app.device_statuses_read(project_id, Err(too_old()));
        list(&mut app, project_id);
        assert!(!app.device_ui.statuses.reading(project_id), "too old");

        for health in [
            crate::daemon_health::State::Unreachable {
                since: std::time::SystemTime::now(),
            },
            crate::daemon_health::State::Responsive,
        ] {
            drop(app.update(Message::DaemonHealth(health)));
        }
        app.device_ui.statuses.wake(project_id);
        list(&mut app, project_id);
        assert!(app.device_ui.statuses.reading(project_id));
    }

    /// Losing the connection partway says nothing of how long the checkouts
    /// take to read, so the project's next listing asks again. A read that
    /// ran out of time does, and rests, or it would keep the device busy.
    #[test]
    fn only_a_read_that_was_cut_off_is_asked_again_without_a_rest() {
        let (mut app, project_id) = listed();
        let started = |app: &mut Cagents, seconds| {
            let Some(at) = Instant::now().checked_sub(Duration::from_secs(seconds)) else {
                return false;
            };
            let read = Read::Asked(at);
            app.device_ui.statuses.projects.insert(project_id, read);
            true
        };
        if !started(&mut app, 45) {
            return;
        }
        let cut_off = ReadFailure::Disconnected {
            device: "amd".into(),
            detail: "reset".into(),
        };
        app.device_statuses_read(project_id, Err(cut_off));
        list(&mut app, project_id);
        assert!(app.device_ui.statuses.reading(project_id), "asked again");

        if !started(&mut app, 120) {
            return;
        }
        let timed_out = ReadFailure::Unserved {
            message: "the daemon did not answer within 120 s".into(),
            timed_out: true,
        };
        app.device_statuses_read(project_id, Err(timed_out));
        list(&mut app, project_id);
        assert!(!app.device_ui.statuses.reading(project_id), "rests");
    }

    fn too_old() -> ReadFailure {
        ReadFailure::Failed(format!(
            "{}: unknown variant `Statuses`",
            cagents_source_control::UNREADABLE_REQUEST
        ))
    }

    /// A window showing a device project whose checkouts it just listed, and
    /// so is reading.
    fn listed() -> (Cagents, ProjectId) {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let project_id = ProjectId::new();
        *app.sidebar_model.projects = vec![SidebarProject::new(
            project_id,
            RepositoryId(project_id.as_uuid()),
            "demo".into(),
            "/srv/device-only/demo/.git".into(),
            Vec::new(),
            Vec::new(),
        )];
        list(&mut app, project_id);
        assert!(app.device_ui.statuses.reading(project_id));
        (app, project_id)
    }

    /// The device lists the project's checkouts once more.
    fn list(app: &mut Cagents, project_id: ProjectId) {
        let generation = app.repository_load.next_generation(project_id);
        drop(app.device_project_loaded(
            project_id,
            generation,
            Ok(crate::device_service::Navigation {
                repository: "/srv/device-only/demo/.git".into(),
                worktrees: vec![crate::device_service::NavigationWorktree {
                    path: "/srv/device-only/demo".into(),
                    branch: Some("refs/heads/main".into()),
                    ..Default::default()
                }],
            }),
        ));
    }
}
