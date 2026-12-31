//! What a daemon goes by when another has read the project before it.

use super::{
    tests::test_project,
    watch_recovery_tests::{complete_scan, git, wait_until},
    *,
};

/// A repository with three linked worktrees, and what its daemons keep of it.
struct Project {
    _directory: tempfile::TempDir,
    repository: PathBuf,
    linked: [PathBuf; 3],
    store: PathBuf,
}

impl Project {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let primary = root.join("primary");
        std::fs::create_dir(&primary).unwrap();
        git(&primary, &["init", "-q", "-b", "main"]);
        git(&primary, &["config", "user.name", "Test"]);
        git(&primary, &["config", "user.email", "test@example.invalid"]);
        git(&primary, &["config", "maintenance.auto", "false"]);
        std::fs::write(primary.join("file"), "first\n").unwrap();
        git(&primary, &["add", "file"]);
        git(&primary, &["commit", "-q", "-m", "first"]);
        let linked = ["one", "two", "three"].map(|name| {
            let path = root.join(name);
            let checkout = path.to_str().unwrap();
            git(&primary, &["worktree", "add", "-q", "-b", name, checkout]);
            path
        });
        Self {
            repository: primary.join(".git"),
            linked,
            store: root.join("work.sqlite3"),
            _directory: directory,
        }
    }

    /// One that has read the project and written down what it read, or `None`
    /// where the filesystem gives nothing to know by that it still holds.
    fn read_before() -> Option<(Self, BTreeMap<PathBuf, u128>)> {
        let project = Self::new();
        let (handle, mut scanner) = project.daemon();
        complete_scan(&mut scanner, &handle);
        scanner.keep_statuses(&handle);
        let asked = project.asked(&handle);
        assert_eq!(asked.len(), 4);
        let kept = project.kept(&handle);
        let local = handle.shared().projects[&project.repository].local.clone();
        let local = local.unwrap();
        let mut worktrees = local.worktrees.iter();
        if worktrees.all(|worktree| local.status(worktree).is_none()) {
            assert!(kept.is_empty());
            return None;
        }
        assert!(kept.iter().eq(asked.keys()));
        Some((project, asked))
    }

    /// A daemon that has just started.
    fn daemon(&self) -> (Handle, Scanner) {
        let handle = Handle::kept_at(&self.store);
        let restored = handle.restore(&[&self.repository]);
        let restored = restored.into_values().next();
        handle
            .shared()
            .track(&self.repository, "project", 0, restored)
            .forge = Forge::NotGitHub;
        (handle, Scanner::default())
    }

    fn tracked<T>(&self, handle: &Handle, act: impl FnOnce(&mut Tracked) -> T) -> T {
        act(handle.shared().projects.get_mut(&self.repository).unwrap())
    }

    /// Scans as when the watcher tells of changes in these `worktrees`.
    fn scan_after_changes_in(
        &self,
        worktrees: &[&PathBuf],
        scanner: &mut Scanner,
        handle: &Handle,
    ) {
        self.tracked(handle, |tracked| {
            let read = &tracked.local.as_ref().unwrap().worktrees;
            let changed = read
                .iter()
                .filter(|worktree| worktrees.contains(&&worktree.path))
                .map(|worktree| worktree.id)
                .collect();
            tracked.pending = Some(git_watch::Change {
                worktrees: changed,
                ..git_watch::Change::default()
            });
            tracked.urgent = true;
        });
        complete_scan(scanner, handle);
    }

    /// When Git was asked for each worktree's status, in the milliseconds that
    /// are written down.
    fn asked(&self, handle: &Handle) -> BTreeMap<PathBuf, u128> {
        self.tracked(handle, |tracked| {
            let local = tracked.local.as_ref().unwrap();
            let worktrees = local.worktrees.iter();
            worktrees
                .map(|worktree| (worktree.path.clone(), worktree.status_asked_at.as_millis()))
                .collect()
        })
    }

    /// The worktrees whose statuses are written down.
    fn kept(&self, handle: &Handle) -> BTreeSet<PathBuf> {
        let kept = handle.store(|store| store.statuses(&self.repository));
        kept.unwrap()
            .into_iter()
            .map(|kept| kept.worktree)
            .collect()
    }
}

/// Those of `now` that were asked for again since `before`.
fn read_again<'a>(
    before: &BTreeMap<PathBuf, u128>,
    now: &'a BTreeMap<PathBuf, u128>,
) -> Vec<&'a PathBuf> {
    now.iter()
        .filter(|(path, asked)| before.get(*path) != Some(*asked))
        .map(|(path, _)| path)
        .collect()
}

#[test]
fn a_daemon_that_starts_reads_only_worktrees_that_moved_since_the_last_one() {
    let Some((project, before)) = Project::read_before() else {
        return;
    };
    let [staged, gone, _] = &project.linked;
    std::fs::write(staged.join("file"), "changed\n").unwrap();
    git(staged, &["add", "file"]);
    git(
        project.repository.parent().unwrap(),
        &["worktree", "remove", gone.to_str().unwrap()],
    );

    let (handle, mut scanner) = project.daemon();
    complete_scan(&mut scanner, &handle);
    let now = project.asked(&handle);
    assert_eq!(now.len(), 3);
    assert_eq!(read_again(&before, &now), [staged]);
    project.tracked(&handle, |tracked| {
        let worktrees = &tracked.local.as_ref().unwrap().worktrees;
        let changed = worktrees.iter().find(|row| row.path == *staged).unwrap();
        assert_eq!(changed.dirty.as_ref().unwrap().paths, 1);
        assert!(tracked.kept.is_none());
        assert!(tracked.last_full_scan.is_none(), "it read only one");
    });

    // The one after it goes by all that this one knows.
    scanner.keep_statuses(&handle);
    assert!(project.kept(&handle).iter().eq(now.keys()));
    let (handle, mut scanner) = project.daemon();
    complete_scan(&mut scanner, &handle);
    assert_eq!(project.asked(&handle), now);
}

#[test]
fn a_status_that_can_no_longer_be_read_is_not_kept() {
    let Some((project, _)) = Project::read_before() else {
        return;
    };
    let (handle, mut scanner) = project.daemon();
    complete_scan(&mut scanner, &handle);
    scanner.keep_statuses(&handle);

    let [broken, edited, _] = &project.linked;
    std::fs::write(project.repository.join("worktrees/one/index"), "broken").unwrap();
    std::fs::write(edited.join("file"), "changed\n").unwrap();
    project.scan_after_changes_in(&[broken, edited], &mut scanner, &handle);
    scanner.keep_statuses(&handle);
    let kept = handle
        .store(|store| store.statuses(&project.repository))
        .unwrap();
    assert_eq!(kept.len(), 3);
    assert!(kept.iter().all(|kept| kept.worktree != *broken));
    let edited = kept.iter().find(|kept| kept.worktree == *edited).unwrap();
    assert_eq!(edited.dirty.paths, 1);
}

#[test]
fn only_the_first_edit_in_a_clean_worktree_is_written_down_at_once() {
    let Some((project, _)) = Project::read_before() else {
        return;
    };
    let (handle, mut scanner) = project.daemon();
    complete_scan(&mut scanner, &handle);
    scanner.keep_statuses(&handle);

    let [edited, ..] = &project.linked;
    for (name, first) in [("file", true), ("another", false)] {
        assert!(!scanner.owes_statuses(&handle));
        std::fs::write(edited.join(name), "changed\n").unwrap();
        project.scan_after_changes_in(&[edited], &mut scanner, &handle);
        assert_eq!(scanner.owes_statuses(&handle), first, "{name}");
        if first {
            scanner.keep_statuses(&handle);
        }
    }
    // The daemon ends here without another turn, as an update has it end.
    let kept = handle
        .store(|store| store.statuses(&project.repository))
        .unwrap();
    let kept = kept.iter().find(|kept| kept.worktree == *edited).unwrap();
    assert_eq!(kept.dirty.paths, 1);
}

#[test]
fn an_edit_that_could_not_be_written_down_waits_for_the_disk_at_the_next_try() {
    let Some((project, _)) = Project::read_before() else {
        return;
    };
    let (handle, mut scanner) = project.daemon();
    complete_scan(&mut scanner, &handle);
    scanner.keep_statuses(&handle);
    let [edited, ..] = &project.linked;
    std::fs::write(edited.join("file"), "changed\n").unwrap();
    project.scan_after_changes_in(&[edited], &mut scanner, &handle);

    let other = rusqlite::Connection::open(&project.store).unwrap();
    other
        .execute_batch(
            "CREATE TRIGGER refuse BEFORE INSERT ON statuses
             BEGIN SELECT RAISE(ABORT, 'no room'); END;",
        )
        .unwrap();
    scanner.keep_statuses(&handle);
    assert!(scanner.edited);
    assert!(
        !scanner.owes_statuses(&handle),
        "it isn't tried at every look"
    );
    other.execute_batch("DROP TRIGGER refuse;").unwrap();
    scanner.keep_statuses(&handle);
    assert!(!scanner.edited);
    let kept = handle
        .store(|store| store.statuses(&project.repository))
        .unwrap();
    let kept = kept.iter().find(|kept| kept.worktree == *edited).unwrap();
    assert_eq!(kept.dirty.paths, 1);
}

#[test]
fn a_fresh_board_goes_by_nothing_an_earlier_daemon_read() {
    let Some((project, before)) = Project::read_before() else {
        return;
    };
    let (handle, mut scanner) = project.daemon();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let selected = [test_project(project.repository.to_str().unwrap())];
            handle.settle(&selected, true, handle.shared());
        });
        wait_until("nobody asked for a scan", || {
            project.tracked(&handle, |tracked| tracked.urgent)
        });
        complete_scan(&mut scanner, &handle);
    });
    let now = project.asked(&handle);
    assert!(read_again(&before, &now).into_iter().eq(now.keys()));
}

#[test]
fn someone_looking_before_the_first_scan_has_what_is_stale_read_after_it() {
    let Some((project, before)) = Project::read_before() else {
        return;
    };
    let (handle, mut scanner) = project.daemon();
    handle.shared().set_watching(true);
    assert!(!handle.shared().read_stale(steady_now() + STALE_LATEST));
    complete_scan(&mut scanner, &handle);
    assert_eq!(project.asked(&handle), before);

    project.tracked(&handle, |tracked| tracked.urgent = true);
    complete_scan(&mut scanner, &handle);
    let now = project.asked(&handle);
    assert!(read_again(&before, &now).into_iter().eq(now.keys()));
}

#[test]
fn a_first_scan_that_failed_is_tried_again_with_what_was_kept() {
    let Some((project, before)) = Project::read_before() else {
        return;
    };
    let (handle, mut scanner) = project.daemon();
    scanner.dispatch(&handle);
    let job = handle.0.jobs.next().unwrap();
    assert!(job.first && job.change.rescan && !job.full);
    handle.publish(job, Err("Git didn't answer".into()));

    project.tracked(&handle, |tracked| tracked.urgent = true);
    complete_scan(&mut scanner, &handle);
    assert_eq!(project.asked(&handle), before);
}
