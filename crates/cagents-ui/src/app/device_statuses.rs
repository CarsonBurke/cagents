//! The changes and commits a device's checkouts hold, which their rows in the
//! sidebar show as a local window's do.

use super::*;
use crate::repository::RepositoryRequest;

/// A project's checkouts rest this many times as long as the device took to
/// read them, so a large repository doesn't keep the device busy.
const REST: u32 = 20;

/// How long a device that predates the request isn't asked again, unless
/// someone refreshes a project.
const OUTDATED_FOR: Duration = Duration::from_secs(10 * 60);

#[derive(Default)]
pub(super) struct State {
    projects: HashMap<ProjectId, Read>,
    /// The checkouts a project's last read didn't get to. The next begins
    /// with them, so no checkout of a large project is always left out.
    left_out: HashMap<ProjectId, HashSet<PathBuf>>,
    outdated: Option<Instant>,
}

#[derive(Clone, Copy)]
enum Read {
    /// Asked for at this time, and not answered yet. `stale` is set when
    /// [`State::wake`] arrives while this read is in flight, so its completion
    /// skips resting and triggers an immediate reread.
    Asked { at: Instant, stale: bool },
    /// Not asked for again before this time.
    Rests(Instant),
}

impl State {
    /// Drops what a project that left the window was asked for.
    pub(super) fn forget(&mut self, project_id: ProjectId) {
        self.projects.remove(&project_id);
        self.left_out.remove(&project_id);
    }

    /// Ends a project's rest, or marks an in-flight read stale so a fresh read
    /// follows when it finishes, since what it holds is known to have changed.
    pub(super) fn wake(&mut self, project_id: ProjectId) {
        match self.projects.get_mut(&project_id) {
            Some(Read::Rests(_)) => {
                self.projects.remove(&project_id);
            }
            Some(Read::Asked { stale, .. }) => {
                *stale = true;
            }
            None => {}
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
            Some(Read::Asked { .. }) => true,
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
        self.projects.insert(
            project_id,
            Read::Asked {
                at: now,
                stale: false,
            },
        );
        true
    }

    /// Records the end of an in-flight read and returns whether another read
    /// is owed immediately because [`Self::wake`] arrived while it ran.
    fn finished(&mut self, project_id: ProjectId, outdated: bool, now: Instant) -> bool {
        self.outdated = outdated.then_some(now);
        let Some(&Read::Asked { at, stale }) = self.projects.get(&project_id) else {
            return false;
        };
        if stale {
            self.projects.remove(&project_id);
            return !outdated;
        }
        self.projects.insert(
            project_id,
            Read::Rests(now + now.saturating_duration_since(at) * REST),
        );
        false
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
        if project.kind != ProjectKind::Git
            || project.worktrees.is_empty()
            || self.project_ui.closed.contains(&project.repository)
        {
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
                cagents_source_control::answer_repository(request, &CancellationToken::default())?
                    .into_statuses()
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result);
            Message::DeviceStatusesRead { project_id, result }
        })
    }

    /// Shows what the device's checkouts hold on their rows. A read that
    /// failed leaves them as they are: the project's own read says when the
    /// device can't be reached.
    pub(super) fn device_statuses_read(
        &mut self,
        project_id: ProjectId,
        result: Result<Vec<(PathBuf, StatusSnapshot)>, String>,
    ) -> Task<Message> {
        let outdated =
            matches!(&result, Err(error) if cagents_source_control::predates_request(error));
        let reread = self
            .device_ui
            .statuses
            .finished(project_id, outdated, Instant::now());
        match result {
            Ok(statuses) => self.apply_device_statuses(project_id, statuses),
            Err(error) => {
                tracing::debug!(%error, "a device's checkouts weren't read");
            }
        }
        if reread {
            self.read_device_statuses(project_id, false)
        } else {
            Task::none()
        }
    }

    fn apply_device_statuses(
        &mut self,
        project_id: ProjectId,
        statuses: Vec<(PathBuf, StatusSnapshot)>,
    ) {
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
            .position(|project| project.id == project_id && project.kind == ProjectKind::Git)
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
        state.finished(project, false, after(2));
        assert!(!state.starts(project, false, after(41)));
        assert!(state.starts(project, true, after(3)));
        state.finished(project, false, after(4));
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
        assert!(
            state.finished(project, false, start + Duration::from_secs(5)),
            "a wake during an in-flight read requests an immediate reread"
        );
        assert!(state.starts(project, false, start + Duration::from_secs(5)));
        assert!(!state.finished(project, false, start + Duration::from_secs(6)));
        assert!(!state.starts(project, false, start + Duration::from_secs(7)));
        state.wake(project);
        assert!(state.starts(project, false, start + Duration::from_secs(7)));
    }

    fn remote_project_app() -> (Cagents, ProjectId) {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let project_id = ProjectId::new();
        let key = ActiveWorktreeKey {
            project_id,
            worktree_id: crate::model::WorktreeId::new(),
            canonical_path: PathBuf::from("/remote/repo"),
        };
        app.sidebar_model = SidebarModel::ready(
            sidebar::SidebarMode::Expanded,
            vec![sidebar::SidebarProject::new(
                project_id,
                crate::repository::RepositoryId::new(),
                "Remote".into(),
                PathBuf::from("/remote/repo/.git"),
                vec![sidebar::test_support::panel_worktree(&key, "main")],
                Vec::new(),
            )],
        );
        (app, project_id)
    }

    #[test]
    fn waking_during_an_in_flight_read_schedules_a_follow_up_read() {
        let (mut app, project_id) = remote_project_app();
        let initial = app.read_device_statuses(project_id, false);
        assert!(initial.units() > 0);
        // A mutation finishes while the earlier status read is still in flight.
        app.device_ui.statuses.wake(project_id);
        assert_eq!(app.read_device_statuses(project_id, false).units(), 0);
        // When the stale read lands, it immediately schedules a fresh read.
        let follow_up = app.device_statuses_read(project_id, Ok(Vec::new()));
        assert!(
            follow_up.units() > 0,
            "completing a stale in-flight read must immediately schedule a fresh read"
        );
        // Without another wake, completing the follow-up rests normally.
        assert_eq!(
            app.device_statuses_read(project_id, Ok(Vec::new())).units(),
            0
        );
    }

    #[test]
    fn waking_during_an_in_flight_read_that_fails_schedules_a_follow_up_read() {
        let (mut app, project_id) = remote_project_app();
        let initial = app.read_device_statuses(project_id, false);
        assert!(initial.units() > 0);
        // A mutation finishes while the earlier status read is still in flight.
        app.device_ui.statuses.wake(project_id);
        assert_eq!(app.read_device_statuses(project_id, false).units(), 0);
        // If the stale read fails with a normal error, the pending reread still runs.
        let follow_up = app.device_statuses_read(project_id, Err("temporary error".into()));
        assert!(
            follow_up.units() > 0,
            "a stale in-flight read ending in a normal error must still schedule a fresh read"
        );
        // Without another wake, a subsequent error does not loop.
        assert_eq!(
            app.device_statuses_read(project_id, Err("still failing".into()))
                .units(),
            0,
            "a non-stale error must not spin in a retry loop"
        );
    }

    #[test]
    fn non_stale_error_does_not_immediately_reread() {
        let (mut app, project_id) = remote_project_app();
        assert!(app.read_device_statuses(project_id, false).units() > 0);
        assert_eq!(
            app.device_statuses_read(project_id, Err("device disconnected".into()))
                .units(),
            0,
            "an ordinary non-stale error must not immediately reread"
        );
    }

    #[test]
    fn stale_outdated_error_honors_backoff_instead_of_rereading() {
        let (mut app, project_id) = remote_project_app();
        assert!(app.read_device_statuses(project_id, false).units() > 0);
        app.device_ui.statuses.wake(project_id);
        let outdated = format!(
            "{}: unknown variant `Statuses`",
            cagents_source_control::UNREADABLE_REQUEST
        );
        assert_eq!(
            app.device_statuses_read(project_id, Err(outdated)).units(),
            0,
            "a device that predates the request must honor outdated backoff instead of rereading"
        );
        assert_eq!(
            app.read_device_statuses(project_id, false).units(),
            0,
            "background reads stay backed off while the device is marked outdated"
        );
        assert!(
            app.read_device_statuses(project_id, true).units() > 0,
            "an explicit refresh still bypasses outdated backoff"
        );
    }

    #[test]
    fn a_device_too_old_to_answer_is_left_alone_for_a_while() {
        let mut state = State::default();
        let (one, other) = (ProjectId::new(), ProjectId::new());
        let start = Instant::now();
        assert!(state.starts(one, false, start));
        state.finished(one, true, start);
        assert!(!state.starts(other, false, start + Duration::from_secs(60)));
        assert!(state.starts(other, true, start + Duration::from_secs(60)));
        assert!(state.starts(one, false, start + OUTDATED_FOR));

        // A wake during an outdated read still honors outdated backoff.
        state.wake(one);
        assert!(!state.finished(one, true, start + OUTDATED_FOR + Duration::from_secs(1)));
        assert!(!state.starts(one, false, start + OUTDATED_FOR + Duration::from_secs(60)));
    }
}
