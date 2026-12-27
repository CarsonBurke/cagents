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
    /// The checkouts known to have changed since they were last told about,
    /// and those a read of their project passed over as nothing shows them.
    /// They are read while the rest of their project rests, once something
    /// shows them: at once, or not before a time where a read of them went
    /// unanswered.
    owed: HashMap<ProjectId, HashMap<PathBuf, Option<Instant>>>,
    /// The checkouts whose files Git is still writing, which would look mostly
    /// deleted. They are read once a listing says that it is done, or when
    /// someone asks: a `git worktree add` that was cut short never is.
    unwritten: HashMap<ProjectId, HashSet<PathBuf>>,
    outdated: Option<Instant>,
}

enum Read {
    /// Asked for at this time, and not answered yet. `stale` is set when
    /// [`State::wake`] arrives while this read is in flight, so its completion
    /// skips resting and triggers an immediate reread.
    Asked {
        at: Instant,
        stale: bool,
        /// How many checkouts it asked for.
        checkouts: u32,
        /// Those of them that were owed, until they are told about.
        owed: HashSet<PathBuf>,
        /// Set for a read of owed checkouts alone: the time the project rests
        /// until, which it leaves as it was unless it took long itself.
        rests: Option<Instant>,
    },
    /// Not asked for again before this time, but for the checkouts owed.
    Rests(Instant),
}

impl State {
    /// Drops what a project that left the window was asked for.
    pub(super) fn forget(&mut self, project_id: ProjectId) {
        self.projects.remove(&project_id);
        self.left_out.remove(&project_id);
        self.owed.remove(&project_id);
        self.unwritten.remove(&project_id);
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
            self.owed
                .entry(project_id)
                .or_default()
                .extend(checkouts.map(|checkout| (checkout, None)));
        }
    }

    /// Takes in a project's listing: the checkouts that appeared in it or
    /// `changed` branch, and those Git has `unwritten` files for.
    pub(super) fn listed(
        &mut self,
        project_id: ProjectId,
        changed: Vec<PathBuf>,
        unwritten: HashSet<PathBuf>,
    ) {
        let written = self.unwritten.remove(&project_id).unwrap_or_default();
        self.owe(
            project_id,
            changed
                .into_iter()
                .chain(written)
                .filter(|checkout| !unwritten.contains(checkout)),
        );
        if !unwritten.is_empty() {
            self.unwritten.insert(project_id, unwritten);
        }
    }

    /// Which of the `shown` checkouts to read now, in the order they are to be
    /// read, and remembers that they are; none while the project waits. The
    /// `hidden` ones are owed until something shows them. `asked` is a read
    /// someone asked for, which doesn't wait.
    fn starts(
        &mut self,
        project_id: ProjectId,
        mut shown: Vec<PathBuf>,
        mut hidden: Vec<PathBuf>,
        asked: bool,
        now: Instant,
    ) -> Vec<PathBuf> {
        let outdated = !asked
            && self
                .outdated
                .is_some_and(|at| now.saturating_duration_since(at) < OUTDATED_FOR);
        let rests = match self.projects.get_mut(&project_id) {
            Some(Read::Asked { stale, rests, .. }) => {
                // One of owed checkouts alone isn't the read asked for.
                *stale |= asked && rests.is_some();
                return Vec::new();
            }
            Some(&mut Read::Rests(until)) if !asked && now < until => Some(until),
            Some(Read::Rests(_)) | None => None,
        };
        if outdated {
            return Vec::new();
        }
        if !asked && let Some(unwritten) = self.unwritten.get(&project_id) {
            shown.retain(|checkout| !unwritten.contains(checkout));
            hidden.retain(|checkout| !unwritten.contains(checkout));
        }
        let mut checkouts = shown;
        let mut before = self.owed.remove(&project_id).unwrap_or_default();
        let mut owed = HashSet::new();
        let mut later = HashMap::new();
        if rests.is_some() {
            checkouts.retain(|checkout| match before.remove_entry(checkout) {
                Some((checkout, Some(due))) if now < due => {
                    later.insert(checkout, Some(due));
                    false
                }
                Some((checkout, _)) => owed.insert(checkout),
                None => false,
            });
            // Those that have since gone are owed no longer.
            later.extend(
                hidden
                    .iter()
                    .filter_map(|checkout| before.remove_entry(checkout)),
            );
        } else {
            owed.extend(
                checkouts
                    .iter()
                    .filter_map(|checkout| before.remove_entry(checkout))
                    .map(|(checkout, _)| checkout),
            );
            later.extend(hidden.into_iter().map(|checkout| (checkout, None)));
        }
        if !later.is_empty() {
            self.owed.insert(project_id, later);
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
                checkouts: checkouts.len().try_into().unwrap_or(u32::MAX),
                owed,
                rests,
            },
        );
        checkouts
    }

    /// Whether something showing `checkouts` has one of them read: one owed
    /// that no read has asked for yet. One that went unanswered waits for the
    /// project's next listing, so that a device out of reach isn't asked over
    /// and over.
    fn owes_any<'a>(
        &self,
        project_id: ProjectId,
        checkouts: impl IntoIterator<Item = &'a Path>,
    ) -> bool {
        self.owed.get(&project_id).is_some_and(|owed| {
            checkouts
                .into_iter()
                .any(|checkout| matches!(owed.get(checkout), Some(None)))
        })
    }

    /// The projects with checkouts to read once something shows them.
    fn owing(&self, now: Instant) -> Vec<ProjectId> {
        if self
            .outdated
            .is_some_and(|at| now.saturating_duration_since(at) < OUTDATED_FOR)
        {
            return Vec::new();
        }
        self.owed
            .iter()
            .filter(|(project_id, owed)| {
                !matches!(self.projects.get(project_id), Some(Read::Asked { .. }))
                    && owed.values().any(Option::is_none)
            })
            .map(|(project_id, _)| *project_id)
            .collect()
    }

    /// Notes that a project's read told of `checkout`.
    fn told(&mut self, project_id: ProjectId, checkout: &Path) {
        if let Some(left_out) = self.left_out.get_mut(&project_id) {
            left_out.remove(checkout);
        }
        if let Some(Read::Asked { owed, .. }) = self.projects.get_mut(&project_id) {
            owed.remove(checkout);
        }
    }

    /// Records the end of an in-flight read, once [`Self::told`] of what it
    /// answered, and returns whether another read is owed immediately because
    /// [`Self::wake`] or [`Self::owe`] arrived while it ran.
    fn finished(&mut self, project_id: ProjectId, outdated: bool, now: Instant) -> bool {
        self.outdated = outdated.then_some(now);
        let (at, stale, checkouts, owed, rests) = match self.projects.remove(&project_id) {
            Some(Read::Asked {
                at,
                stale,
                checkouts,
                owed,
                rests,
            }) => (at, stale, checkouts, owed, rests),
            Some(resting @ Read::Rests(_)) => {
                self.projects.insert(project_id, resting);
                return false;
            }
            None => return false,
        };
        let took = now.saturating_duration_since(at);
        let again = !outdated
            && (stale
                || self
                    .owed
                    .get(&project_id)
                    .is_some_and(|owed| owed.values().any(Option::is_none)));
        // One that changed and went unanswered is asked for again, resting as
        // long after its share of the read as a project does after its own.
        if !owed.is_empty() {
            let due = now + took * REST / checkouts.max(1);
            let still = self.owed.entry(project_id).or_default();
            for checkout in owed {
                still.entry(checkout).or_insert(Some(due));
            }
        }
        if !stale {
            // Many can be owed at once, when a list of them is unfolded.
            let until = rests.unwrap_or(now).max(now + took * REST);
            self.projects.insert(project_id, Read::Rests(until));
        }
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
        let inspected = self.inspected_device_checkouts();
        let showing = self
            .shown_device_checkouts(project, &inspected)
            .collect::<HashSet<_>>();
        let (shown, hidden) = project
            .worktrees
            .iter()
            .map(|row| row.path.clone())
            .partition(move |path| showing.contains(path.as_path()));
        let checkouts =
            self.device_ui
                .statuses
                .starts(project_id, shown, hidden, asked, Instant::now());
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

    /// The checkouts the inspectors on screen show, and the active one.
    fn inspected_device_checkouts(&self) -> Vec<ActiveWorktreeKey> {
        // A folded Changes section counts from the row, and reads nothing.
        self.workspace
            .mounted_visibility()
            .filter(|(card, _)| self.pane_inspectors.is_visible(*card))
            .filter_map(|(card, _)| self.pane_worktree_key(card, &self.work_summary(card).scope))
            .chain(self.sidebar_state.active_worktree().cloned())
            .collect()
    }

    /// The checkouts of `project` whose changes and commits something on
    /// screen shows, some more than once: their rows, those `inspected`, or a
    /// dialog that says what stays behind.
    fn shown_device_checkouts<'a>(
        &'a self,
        project: &'a SidebarProject,
        inspected: &'a [ActiveWorktreeKey],
    ) -> impl Iterator<Item = &'a Path> {
        let rows: Vec<_> = if self.shows_worktrees_pane() {
            project.worktrees.iter().collect()
        } else {
            let compact = self.projects_sidebar_mode() == SidebarMode::Compact;
            self.sidebar_state.drawn_worktrees(project, compact)
        };
        let new_worktree = self
            .dialogs
            .worktree
            .as_ref()
            .filter(|dialog| dialog.project_id == project.id)
            .map(|_| project.primary_worktree());
        let pull_request = self
            .dialogs
            .pull_request
            .as_ref()
            .filter(|dialog| dialog.project_id == project.id)
            .and_then(|dialog| dialog.worktree.as_deref());
        rows.into_iter()
            .map(|row| row.path.as_path())
            .chain(
                inspected
                    .iter()
                    .filter(move |key| key.project_id == project.id)
                    .map(|key| key.canonical_path.as_path()),
            )
            .chain(new_worktree)
            .chain(pull_request)
    }

    /// Reads the checkouts that came into view in this update and were passed
    /// over or changed while nothing showed them.
    pub(super) fn read_device_statuses_shown(&mut self) -> Option<Task<Message>> {
        let statuses = &self.device_ui.statuses;
        if statuses.owed.is_empty() {
            return None;
        }
        let mut due = statuses.owing(Instant::now());
        if due.is_empty() {
            return None;
        }
        // Found once: this runs in every update while anything is owed.
        let inspected = self.inspected_device_checkouts();
        due.retain(|project_id| {
            self.sidebar_model
                .project(*project_id)
                .is_some_and(|project| {
                    statuses.owes_any(
                        *project_id,
                        self.shown_device_checkouts(project, &inspected),
                    )
                })
        });
        (!due.is_empty()).then(|| {
            Task::batch(
                due.into_iter()
                    .map(|project_id| self.read_device_statuses(project_id, false)),
            )
        })
    }

    /// Has the checkouts read that a change made from this window, in the one
    /// `key` names, can have changed. A transfer changes every one: what
    /// reached or came from a remote is compared with each branch that
    /// follows it.
    pub(super) fn owe_device_statuses_after(
        &mut self,
        key: &ActiveWorktreeKey,
        kind: MutationKind,
    ) {
        if matches!(
            kind,
            MutationKind::Push | MutationKind::Fetch | MutationKind::Pull
        ) {
            self.device_ui.statuses.wake(key.project_id);
            return;
        }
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
        match result {
            Ok(statuses) => self.apply_device_statuses(project_id, statuses),
            Err(error) => {
                tracing::debug!(%error, "a device's checkouts weren't read");
            }
        }
        let reread = self
            .device_ui
            .statuses
            .finished(project_id, outdated, Instant::now());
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
                .starts(project_id, vec!["/a".into()], Vec::new(), asked, now)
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
        assert_eq!(
            state.starts(project, all(), Vec::new(), false, start),
            all()
        );
        for told in ["/a", "/b"] {
            state.told(project, Path::new(told));
        }
        state.finished(project, false, start);
        assert_eq!(
            state.starts(project, all(), Vec::new(), true, start),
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
        assert_eq!(
            state.starts(project, all(), Vec::new(), false, start),
            all()
        );
        assert!(!state.finished(project, false, after(10)));

        // One that has since gone is not asked for.
        state.owe(project, paths(&["/b", "/gone"]));
        assert_eq!(
            state.starts(project, all(), Vec::new(), false, after(11)),
            paths(&["/b"])
        );
        state.told(project, Path::new("/b"));
        // Another changes meanwhile, and is read next.
        state.owe(project, paths(&["/c"]));
        assert!(
            state
                .starts(project, all(), Vec::new(), false, after(12))
                .is_empty()
        );
        assert!(state.finished(project, false, after(13)));
        assert_eq!(
            state.starts(project, all(), Vec::new(), false, after(13)),
            paths(&["/c"])
        );
        state.told(project, Path::new("/c"));
        assert!(!state.finished(project, false, after(14)));

        // The project rests as long as its own read asked for.
        assert!(
            state
                .starts(project, all(), Vec::new(), false, after(209))
                .is_empty()
        );
        assert_eq!(
            state
                .starts(project, all(), Vec::new(), false, after(210))
                .len(),
            3
        );
    }

    #[test]
    fn a_changed_checkout_that_went_unanswered_is_asked_for_again_later() {
        let mut state = State::default();
        let project = ProjectId::new();
        let start = Instant::now();
        let after = |seconds| start + Duration::from_secs(seconds);
        let paths = |names: &[&str]| names.iter().map(PathBuf::from).collect::<Vec<_>>();
        let all = || paths(&["/a", "/b", "/c", "/d"]);

        // A read of them all fails, or leaves out one that had changed.
        state.owe(project, paths(&["/b", "/c"]));
        assert_eq!(
            state.starts(project, all(), Vec::new(), false, start).len(),
            4
        );
        state.told(project, Path::new("/c"));
        assert!(!state.finished(project, false, after(4)), "not at once");
        // Its share of the read is a second, so it waits twenty.
        assert!(
            state
                .starts(project, all(), Vec::new(), false, after(23))
                .is_empty()
        );
        assert_eq!(
            state.starts(project, all(), Vec::new(), false, after(24)),
            paths(&["/b"])
        );
        // A read of it alone is no different.
        assert!(!state.finished(project, false, after(25)));
        assert!(
            state
                .starts(project, all(), Vec::new(), false, after(44))
                .is_empty()
        );
        assert_eq!(
            state.starts(project, all(), Vec::new(), false, after(45)),
            paths(&["/b"])
        );
        // One that changes again doesn't wait.
        assert!(!state.finished(project, false, after(46)));
        state.owe(project, paths(&["/b"]));
        assert_eq!(
            state.starts(project, all(), Vec::new(), false, after(47)),
            paths(&["/b"])
        );
        state.told(project, Path::new("/b"));
        assert!(!state.finished(project, false, after(48)));
        assert!(
            state
                .starts(project, all(), Vec::new(), false, after(83))
                .is_empty()
        );
    }

    #[test]
    fn all_checkouts_are_read_after_a_read_of_some_if_someone_asked_or_any_changed() {
        for asked in [true, false] {
            let mut state = State::default();
            let project = ProjectId::new();
            let start = Instant::now();
            let after = |seconds| start + Duration::from_secs(seconds);
            let all = || ["/a", "/b"].map(PathBuf::from).to_vec();
            assert_eq!(
                state.starts(project, all(), Vec::new(), false, start).len(),
                2
            );
            assert!(!state.finished(project, false, after(10)));
            state.owe(project, [PathBuf::from("/b")]);
            assert_eq!(
                state
                    .starts(project, all(), Vec::new(), false, after(11))
                    .len(),
                1
            );
            if asked {
                assert!(
                    state
                        .starts(project, all(), Vec::new(), true, after(12))
                        .is_empty()
                );
            } else {
                state.wake(project);
            }
            assert!(state.finished(project, false, after(13)));
            assert_eq!(
                state
                    .starts(project, all(), Vec::new(), false, after(13))
                    .len(),
                2
            );
            // The changed one went unanswered twice, and is still owed.
            state.told(project, Path::new("/a"));
            assert!(!state.finished(project, false, after(15)));
            assert_eq!(
                state.starts(project, all(), Vec::new(), false, after(35)),
                [PathBuf::from("/b")]
            );
        }
    }

    #[test]
    fn a_checkout_nothing_shows_is_read_once_it_is_shown() {
        let mut state = State::default();
        let project = ProjectId::new();
        let start = Instant::now();
        let after = |seconds| start + Duration::from_secs(seconds);
        let paths = |names: &[&str]| names.iter().map(PathBuf::from).collect::<Vec<_>>();
        let tell = |state: &mut State, names: &[&str]| {
            for name in names {
                state.told(project, Path::new(name));
            }
        };
        let a = || paths(&["/a"]);
        assert_eq!(
            state.starts(project, a(), paths(&["/b", "/c"]), false, start),
            a()
        );
        tell(&mut state, &["/a"]);
        state.finished(project, false, after(10));
        assert!(!state.owes_any(project, [Path::new("/a")]));
        // Nothing is read for one that changed out of view.
        state.owe(project, paths(&["/b"]));
        assert!(
            state
                .starts(project, a(), paths(&["/b", "/c"]), false, after(11))
                .is_empty()
        );

        // The list is unfolded.
        assert_eq!(state.owing(after(12)), [project]);
        assert!(state.owes_any(project, [Path::new("/a"), Path::new("/c")]));
        let all = || paths(&["/a", "/b", "/c"]);
        assert_eq!(
            state.starts(project, all(), Vec::new(), false, after(12)),
            paths(&["/b", "/c"])
        );
        assert!(state.owing(after(12)).is_empty(), "being read");
        tell(&mut state, &["/b"]);
        assert!(!state.finished(project, false, after(112)));
        // The one left out waits for a listing, so it isn't asked for over
        // and over, and the others rest after so long a read.
        assert!(state.owing(after(100_000)).is_empty());
        assert!(
            state
                .starts(project, all(), Vec::new(), false, after(1_111))
                .is_empty()
        );
        assert_eq!(
            state.starts(project, all(), Vec::new(), false, after(1_112)),
            paths(&["/c"])
        );
        tell(&mut state, &["/c"]);
        state.finished(project, false, after(1_113));
        assert!(
            state
                .starts(project, all(), Vec::new(), false, after(2_111))
                .is_empty()
        );
        assert_eq!(
            state
                .starts(project, all(), Vec::new(), false, after(2_112))
                .len(),
            3
        );
    }

    #[test]
    fn a_checkout_git_is_still_writing_is_read_once_it_is_done() {
        let mut state = State::default();
        let project = ProjectId::new();
        let start = Instant::now();
        let all = || ["/a", "/b"].map(PathBuf::from).to_vec();
        state.listed(project, all(), HashSet::from(["/b".into()]));
        assert_eq!(
            state.starts(project, all(), Vec::new(), false, start),
            [PathBuf::from("/a")]
        );
        state.told(project, Path::new("/a"));
        state.finished(project, false, start + Duration::from_secs(1));
        assert!(state.owing(start).is_empty());
        // Nor does a read of them all ask for it, unless someone did.
        let asked = start + Duration::from_secs(2);
        state.wake(project);
        assert_eq!(
            state.starts(project, all(), Vec::new(), false, asked),
            [PathBuf::from("/a")]
        );
        state.told(project, Path::new("/a"));
        state.finished(project, false, asked);
        assert_eq!(
            state.starts(project, all(), Vec::new(), true, asked).len(),
            2
        );
        state.told(project, Path::new("/a"));
        state.told(project, Path::new("/b"));
        state.finished(project, false, asked + Duration::from_secs(10));

        state.listed(project, Vec::new(), HashSet::new());
        let done = asked + Duration::from_secs(11);
        assert_eq!(
            state.starts(project, all(), Vec::new(), false, done),
            [PathBuf::from("/b")]
        );
    }

    #[test]
    fn checkouts_changed_while_all_were_hidden_are_read_once_shown() {
        let mut state = State::default();
        let project = ProjectId::new();
        let start = Instant::now();
        assert!(state.begins(project, false, start));
        state.told(project, Path::new("/a"));
        state.finished(project, false, start + Duration::from_secs(10));
        // A push may have changed any of them, and none has a row.
        let later = start + Duration::from_secs(11);
        state.wake(project);
        assert!(
            state
                .starts(project, Vec::new(), vec!["/a".into()], false, later)
                .is_empty()
        );
        assert_eq!(state.owing(later), [project]);
        assert!(state.owes_any(project, [Path::new("/a")]));
        assert!(state.begins(project, false, later));
    }

    #[test]
    fn a_read_of_every_checkout_pays_what_is_owed() {
        let mut state = State::default();
        let project = ProjectId::new();
        let start = Instant::now();
        state.owe(project, [PathBuf::from("/a")]);
        assert!(state.begins(project, false, start));
        state.told(project, Path::new("/a"));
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
        app.sidebar_state
            .set_sidebar_worktrees(crate::settings::SidebarWorktrees::Expanded);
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

    /// What the next read of the project asks the device for.
    fn next_read(app: &mut Cagents, project_id: ProjectId) -> Vec<PathBuf> {
        let project = app.sidebar_model.project(project_id).unwrap();
        let checkouts = project
            .worktrees
            .iter()
            .map(|row| row.path.clone())
            .collect();
        (app.device_ui.statuses).starts(project_id, checkouts, Vec::new(), false, Instant::now())
    }

    /// Answers for every checkout, slowly enough that the project rests.
    fn answer(app: &mut Cagents, project_id: ProjectId, checkouts: &[PathBuf]) {
        if let Some(Read::Asked { at, .. }) = app.device_ui.statuses.projects.get_mut(&project_id) {
            *at -= Duration::from_secs(60);
        }
        let statuses = checkouts
            .iter()
            .map(|path| (path.clone(), StatusSnapshot::default()))
            .collect();
        drop(app.device_statuses_read(project_id, Ok(statuses)));
    }

    #[test]
    fn a_listing_has_only_the_checkouts_it_changed_read() {
        use crate::device_service::{Navigation, NavigationWorktree};
        let repository = PathBuf::from("/device/repo/.git");
        let row = |name: &str, branch: &str, reason: Option<&str>| NavigationWorktree {
            path: PathBuf::from("/device").join(name),
            branch: Some(format!("refs/heads/{branch}")),
            locked: reason.is_some(),
            lock_reason: reason.map(Into::into),
            ..Default::default()
        };
        let (mut app, project_id) = remote_project_app();
        app.sidebar_model.projects[0].repository = repository.clone();
        let mut generation = 0;
        let mut list = |app: &mut Cagents, worktrees: Vec<NavigationWorktree>| {
            generation += 1;
            app.repository_load
                .generations
                .insert(project_id, generation);
            drop(app.device_project_loaded(
                project_id,
                generation,
                Ok(Navigation {
                    repository: repository.clone(),
                    worktrees,
                }),
            ));
        };
        let reading = |app: &Cagents| match app.device_ui.statuses.projects.get(&project_id) {
            Some(Read::Asked { owed, rests, .. }) => {
                assert!(rests.is_some(), "only the changed ones");
                let mut owed = owed.iter().cloned().collect::<Vec<_>>();
                owed.sort();
                owed
            }
            _ => Vec::new(),
        };
        let paths = |names: &[&str]| {
            names
                .iter()
                .map(|name| PathBuf::from("/device").join(name))
                .collect::<Vec<_>>()
        };

        let main = || row("repo", "main", None);
        list(&mut app, vec![main(), row("b", "b", None)]);
        answer(&mut app, project_id, &paths(&["repo", "b"]));
        list(&mut app, vec![main(), row("b", "b", None)]);
        assert!(reading(&app).is_empty(), "nothing changed");

        // Git is still writing the files of the one that appeared.
        let written = Some("initializing");
        list(
            &mut app,
            vec![main(), row("b", "b", None), row("c", "c", written)],
        );
        assert!(reading(&app).is_empty());
        list(
            &mut app,
            vec![main(), row("b", "b2", None), row("c", "c", None)],
        );
        assert_eq!(reading(&app), paths(&["b", "c"]));
        answer(&mut app, project_id, &paths(&["b", "c"]));
        list(
            &mut app,
            vec![main(), row("b", "b2", None), row("c", "c", None)],
        );
        assert!(reading(&app).is_empty());
    }

    #[test]
    fn a_checkout_is_read_once_its_row_is_drawn() {
        use crate::settings::SidebarWorktrees;
        let (mut app, project_id) = remote_project_app();
        let main = app.sidebar_model.projects[0].worktrees[0].path.clone();
        let mut other = app.sidebar_model.projects[0].worktrees[0].clone();
        other.id = crate::model::WorktreeId::new();
        other.path = "/device/other".into();
        app.sidebar_model.projects[0].worktrees.push(other.clone());
        let asked_for = |app: &Cagents| match app.device_ui.statuses.projects.get(&project_id) {
            Some(Read::Asked { checkouts, .. }) => *checkouts,
            _ => 0,
        };

        // Folded, the group draws the main checkout alone.
        app.sidebar_state
            .set_sidebar_worktrees(SidebarWorktrees::Grouped);
        assert!(app.read_device_statuses(project_id, false).units() > 0);
        assert_eq!(asked_for(&app), 1);
        answer(&mut app, project_id, &[main]);
        assert!(app.read_device_statuses_shown().is_none());

        app.sidebar_state
            .set_sidebar_worktrees(SidebarWorktrees::Expanded);
        assert!(app.read_device_statuses_shown().is_some());
        assert_eq!(asked_for(&app), 1, "the one that hadn't been read");
        assert!(app.read_device_statuses_shown().is_none(), "being read");
        // One the device can't answer for isn't asked for over and over.
        drop(app.device_statuses_read(project_id, Err("disconnected".into())));
        assert!(app.read_device_statuses_shown().is_none());
    }

    #[test]
    fn a_transfer_has_every_checkout_read_and_a_commit_only_its_own() {
        for (kind, read) in [
            (MutationKind::Commit, 1),
            (MutationKind::Stage, 1),
            (MutationKind::Push, 2),
            (MutationKind::Fetch, 2),
            (MutationKind::Pull, 2),
        ] {
            let (mut app, project_id) = remote_project_app();
            let mut other = app.sidebar_model.projects[0].worktrees[0].clone();
            other.id = crate::model::WorktreeId::new();
            other.path = "/device/other".into();
            app.sidebar_model.projects[0].worktrees.push(other.clone());
            let all = next_read(&mut app, project_id);
            assert_eq!(all.len(), 2);
            answer(&mut app, project_id, &all);
            assert!(next_read(&mut app, project_id).is_empty(), "resting");

            let key = ActiveWorktreeKey {
                project_id,
                worktree_id: other.id,
                canonical_path: other.path.clone(),
            };
            app.owe_device_statuses_after(&key, kind);
            assert_eq!(next_read(&mut app, project_id).len(), read, "{kind:?}");
        }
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
