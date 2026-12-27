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
    /// The checkouts a project's reads asked for and weren't told about. The
    /// next begins with them, so no checkout of a large project is always
    /// left out.
    left_out: HashMap<ProjectId, HashSet<PathBuf>>,
    /// The checkouts known to have changed since they were last asked for,
    /// which are read while the rest of their project rests.
    owed: HashMap<ProjectId, HashSet<PathBuf>>,
    outdated: Option<Instant>,
}

enum Read {
    /// Asked for at this time, and not answered yet. `stale` is set when
    /// [`State::wake`] arrives while this read is in flight, so its completion
    /// skips resting and triggers an immediate reread.
    Asked {
        at: Instant,
        stale: bool,
        partial: Option<Partial>,
    },
    /// Not asked for again before this time, but for the checkouts owed.
    Rests(Instant),
}

/// A read of owed checkouts alone.
struct Partial {
    checkouts: Vec<PathBuf>,
    /// The time the project rests until, which this read leaves as it was.
    rests: Instant,
}

impl State {
    /// Drops what a project that left the window was asked for.
    pub(super) fn forget(&mut self, project_id: ProjectId) {
        self.projects.remove(&project_id);
        self.left_out.remove(&project_id);
        self.owed.remove(&project_id);
    }

    /// Ends a project's rest, or marks an in-flight read stale so a fresh read
    /// follows when it finishes, since what any of its checkouts holds may
    /// have changed. [`Self::owe`] is for a change to known checkouts.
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

    /// Has `checkouts` read without waiting for the project's rest to end,
    /// or again after a read in flight, which may have missed their change.
    /// The project's other checkouts go on resting: in one with a thousand,
    /// some checkout changes branch every few minutes.
    pub(super) fn owe(
        &mut self,
        project_id: ProjectId,
        checkouts: impl IntoIterator<Item = PathBuf>,
    ) {
        let mut checkouts = checkouts.into_iter().peekable();
        if checkouts.peek().is_some() {
            self.owed.entry(project_id).or_default().extend(checkouts);
        }
    }

    /// The checkouts to read now, in the order they are to be read, and
    /// remembers that they are; none while the project waits. `asked` is a
    /// read someone asked for, which doesn't wait.
    fn starts(
        &mut self,
        project_id: ProjectId,
        mut checkouts: Vec<PathBuf>,
        asked: bool,
        now: Instant,
    ) -> Vec<PathBuf> {
        let outdated = !asked
            && self
                .outdated
                .is_some_and(|at| now.saturating_duration_since(at) < OUTDATED_FOR);
        let rests = match self.projects.get(&project_id) {
            Some(Read::Asked { .. }) => return Vec::new(),
            Some(&Read::Rests(until)) if !asked && now < until => Some(until),
            Some(Read::Rests(_)) | None => None,
        };
        if outdated {
            return Vec::new();
        }
        // A read of them all pays what is owed too.
        let owed = self.owed.remove(&project_id).unwrap_or_default();
        if rests.is_some() {
            checkouts.retain(|checkout| owed.contains(checkout));
        }
        if checkouts.is_empty() {
            return checkouts;
        }
        let left_out = self.left_out.entry(project_id).or_default();
        checkouts.sort_by_key(|checkout| !left_out.contains(checkout));
        if rests.is_none() {
            left_out.clear();
        }
        left_out.extend(checkouts.iter().cloned());
        self.projects.insert(
            project_id,
            Read::Asked {
                at: now,
                stale: false,
                partial: rests.map(|rests| Partial {
                    checkouts: checkouts.clone(),
                    rests,
                }),
            },
        );
        checkouts
    }

    /// Notes that a project's read told of `checkout`.
    fn told(&mut self, project_id: ProjectId, checkout: &Path) {
        if let Some(left_out) = self.left_out.get_mut(&project_id) {
            left_out.remove(checkout);
        }
    }

    /// Records the end of an in-flight read and returns whether another read
    /// is owed immediately because [`Self::wake`] or [`Self::owe`] arrived
    /// while it ran.
    fn finished(&mut self, project_id: ProjectId, outdated: bool, now: Instant) -> bool {
        self.ended(project_id, false, outdated, now)
    }

    /// [`Self::finished`] for a read that got no answer. The checkouts it
    /// was owed still are, but wait for the project's next read.
    fn failed(&mut self, project_id: ProjectId, outdated: bool, now: Instant) -> bool {
        self.ended(project_id, true, outdated, now)
    }

    fn ended(&mut self, project_id: ProjectId, failed: bool, outdated: bool, now: Instant) -> bool {
        self.outdated = outdated.then_some(now);
        let (at, stale, partial) = match self.projects.remove(&project_id) {
            Some(Read::Asked { at, stale, partial }) => (at, stale, partial),
            Some(rests @ Read::Rests(_)) => {
                self.projects.insert(project_id, rests);
                return false;
            }
            None => return false,
        };
        if stale {
            return !outdated;
        }
        let again = !outdated && self.owed.contains_key(&project_id);
        let until = match partial {
            Some(partial) => {
                if failed {
                    self.owe(project_id, partial.checkouts);
                }
                partial.rests
            }
            None => now + now.saturating_duration_since(at) * REST,
        };
        self.projects.insert(project_id, Read::Rests(until));
        again
    }
}

impl Cagents {
    /// Asks the device what a project's checkouts hold, unless it is being
    /// asked already. If it was a moment ago, only those owed are asked for.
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
        let worktree = project.primary_worktree().to_path_buf();
        let checkouts = project
            .worktrees
            .iter()
            .map(|row| row.path.clone())
            .collect();
        let checkouts =
            self.device_ui
                .statuses
                .starts(project_id, checkouts, asked, Instant::now());
        if checkouts.is_empty() {
            return Task::none();
        }
        let request = RepositoryRequest::Statuses {
            worktree,
            checkouts,
        };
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

    /// Has the checkout `key` names read while the others of its project rest.
    pub(super) fn owe_device_status(&mut self, key: &ActiveWorktreeKey) {
        let checkout = self
            .sidebar_model
            .project(key.project_id)
            .and_then(|project| {
                project
                    .worktrees
                    .iter()
                    .find(|row| row.id == key.worktree_id)
            })
            .map(|row| row.path.clone());
        self.device_ui.statuses.owe(key.project_id, checkout);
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
        let reads = &mut self.device_ui.statuses;
        let now = Instant::now();
        let reread = match result {
            Ok(statuses) => {
                let reread = reads.finished(project_id, outdated, now);
                self.apply_device_statuses(project_id, statuses);
                reread
            }
            Err(error) => {
                tracing::debug!(%error, "a device's checkouts weren't read");
                reads.failed(project_id, outdated, now)
            }
        };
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
        for (path, status) in statuses {
            self.device_ui.statuses.told(project_id, &path);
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

    impl State {
        /// [`State::starts`] for a project of one checkout.
        fn begins(&mut self, project_id: ProjectId, asked: bool, now: Instant) -> bool {
            !self
                .starts(project_id, vec!["/a".into()], asked, now)
                .is_empty()
        }
    }

    #[test]
    fn a_slow_device_rests_between_reads_unless_someone_asks() {
        let mut state = State::default();
        let project = ProjectId::new();
        let start = Instant::now();
        let after = |seconds| start + Duration::from_secs(seconds);
        assert!(state.begins(project, false, start));
        assert!(!state.begins(project, true, after(1)), "still being read");
        state.finished(project, false, after(2));
        assert!(!state.begins(project, false, after(41)));
        assert!(state.begins(project, true, after(3)));
        state.finished(project, false, after(4));
        assert!(state.begins(project, false, after(24)));
    }

    #[test]
    fn a_checkout_the_last_read_did_not_get_to_is_read_first() {
        let mut state = State::default();
        let project = ProjectId::new();
        let start = Instant::now();
        let paths = |names: &[&str]| names.iter().map(PathBuf::from).collect::<Vec<_>>();
        let all = || paths(&["/a", "/b", "/c"]);
        assert_eq!(state.starts(project, all(), false, start), all());
        for told in ["/a", "/b"] {
            state.told(project, Path::new(told));
        }
        state.finished(project, false, start);
        assert_eq!(
            state.starts(project, all(), true, start),
            paths(&["/c", "/a", "/b"])
        );
    }

    #[test]
    fn a_checkout_that_changed_is_read_while_the_others_rest() {
        let mut state = State::default();
        let project = ProjectId::new();
        let start = Instant::now();
        let after = |seconds| start + Duration::from_secs(seconds);
        let paths = |names: &[&str]| names.iter().map(PathBuf::from).collect::<Vec<_>>();
        let all = || paths(&["/a", "/b", "/c"]);
        assert_eq!(state.starts(project, all(), false, start), all());
        assert!(!state.finished(project, false, after(10)));

        // One that has since gone is not asked for.
        state.owe(project, paths(&["/b", "/gone"]));
        assert_eq!(
            state.starts(project, all(), false, after(11)),
            paths(&["/b"])
        );
        // Another changes meanwhile, and is read next.
        state.owe(project, paths(&["/c"]));
        assert!(state.starts(project, all(), false, after(12)).is_empty());
        assert!(state.finished(project, false, after(13)));
        assert_eq!(
            state.starts(project, all(), false, after(13)),
            paths(&["/c"])
        );
        assert!(!state.finished(project, false, after(14)));

        // The project rests as long as its own read asked for.
        assert!(state.starts(project, all(), false, after(209)).is_empty());
        assert_eq!(state.starts(project, all(), false, after(210)).len(), 3);
    }

    #[test]
    fn a_changed_checkout_whose_read_failed_is_read_with_the_next() {
        let mut state = State::default();
        let project = ProjectId::new();
        let start = Instant::now();
        let after = |seconds| start + Duration::from_secs(seconds);
        assert!(state.begins(project, false, start));
        assert!(!state.finished(project, false, after(10)));
        state.owe(project, [PathBuf::from("/a")]);
        assert!(state.begins(project, false, after(11)));
        assert!(!state.failed(project, false, after(12)), "not at once");
        assert!(state.begins(project, false, after(13)));
        assert!(!state.finished(project, false, after(14)));
        assert!(!state.begins(project, false, after(15)));
    }

    #[test]
    fn a_read_of_every_checkout_pays_what_is_owed() {
        let mut state = State::default();
        let project = ProjectId::new();
        let start = Instant::now();
        state.owe(project, [PathBuf::from("/a")]);
        assert!(state.begins(project, false, start));
        assert!(!state.finished(project, false, start + Duration::from_secs(1)));
        assert!(!state.begins(project, false, start + Duration::from_secs(2)));
    }

    #[test]
    fn a_change_to_any_checkout_ends_the_rest_but_not_a_read() {
        let mut state = State::default();
        let project = ProjectId::new();
        let start = Instant::now();
        assert!(state.begins(project, false, start));
        state.wake(project);
        assert!(!state.begins(project, false, start), "still being read");
        assert!(
            state.finished(project, false, start + Duration::from_secs(5)),
            "a wake during an in-flight read requests an immediate reread"
        );
        assert!(state.begins(project, false, start + Duration::from_secs(5)));
        assert!(!state.finished(project, false, start + Duration::from_secs(6)));
        assert!(!state.begins(project, false, start + Duration::from_secs(7)));
        state.wake(project);
        assert!(state.begins(project, false, start + Duration::from_secs(7)));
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
        assert!(state.begins(one, false, start));
        state.finished(one, true, start);
        assert!(!state.begins(other, false, start + Duration::from_secs(60)));
        assert!(state.begins(other, true, start + Duration::from_secs(60)));
        assert!(state.begins(one, false, start + OUTDATED_FOR));

        // A wake during an outdated read still honors outdated backoff.
        state.wake(one);
        assert!(!state.finished(one, true, start + OUTDATED_FOR + Duration::from_secs(1)));
        assert!(!state.begins(one, false, start + OUTDATED_FOR + Duration::from_secs(60)));
    }
}
