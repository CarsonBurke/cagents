//! Drive the Work board's scan and watch transitions with real Git checkouts.
use super::*;
use notify::{
    Event, EventKind, RecursiveMode, Watcher,
    event::{CreateKind, RemoveKind},
};

type WatchCallback = Box<dyn FnMut(notify::Result<Event>) + Send>;

#[derive(Default)]
struct WatchState {
    registered: BTreeMap<PathBuf, RecursiveMode>,
    callback: Option<WatchCallback>,
    quota: Option<Quota>,
}

struct Quota {
    path: PathBuf,
    refusing: bool,
    attempts: usize,
}

/// Records what the real monitor registers and delivers only events those
/// watches could receive. Native delivery is exercised in cagents-git-watch.
#[derive(Clone, Default)]
pub(super) struct WatchFixture(Arc<Mutex<WatchState>>);

impl WatchFixture {
    pub(super) fn start(&self, wake: impl Fn() + Send + Sync + 'static) -> git_watch::Monitor {
        let watcher = self.clone();
        git_watch::Monitor::start_for_test(wake, move |callback| {
            watcher.0.lock().unwrap().callback = Some(callback);
            Ok(watcher.clone())
        })
        .unwrap()
    }

    fn with_quota_refusal(path: PathBuf) -> Self {
        let fixture = Self::default();
        fixture.0.lock().unwrap().quota = Some(Quota {
            path,
            refusing: true,
            attempts: 0,
        });
        fixture
    }

    fn allow_registration(&self) {
        self.0.lock().unwrap().quota.as_mut().unwrap().refusing = false;
    }

    fn attempts(&self) -> usize {
        self.0.lock().unwrap().quota.as_ref().unwrap().attempts
    }

    fn watches(&self, path: &Path) -> bool {
        self.0.lock().unwrap().registered.contains_key(path)
    }

    pub(super) fn emit(&self, kind: EventKind, path: PathBuf) {
        let mut state = self.0.lock().unwrap();
        assert!(
            path.ancestors()
                .skip(1)
                .enumerate()
                .any(|(depth, directory)| {
                    state
                        .registered
                        .get(directory)
                        .is_some_and(|mode| depth == 0 || *mode == RecursiveMode::Recursive)
                }),
            "no registered watch can see {path:?}"
        );
        state.callback.as_mut().unwrap()(Ok(Event::new(kind).add_path(path)));
    }
}

impl Watcher for WatchFixture {
    fn new<F: notify::EventHandler>(_: F, _: notify::Config) -> notify::Result<Self> {
        unreachable!("start installs the monitor's callback")
    }

    fn watch(&mut self, path: &Path, mode: RecursiveMode) -> notify::Result<()> {
        let mut state = self.0.lock().unwrap();
        if let Some(quota) = &mut state.quota
            && path == quota.path
        {
            quota.attempts += 1;
            if quota.refusing {
                return Err(
                    notify::Error::new(notify::ErrorKind::MaxFilesWatch).add_path(path.to_owned())
                );
            }
        }
        state.registered.insert(path.to_owned(), mode);
        Ok(())
    }

    fn unwatch(&mut self, path: &Path) -> notify::Result<()> {
        self.0
            .lock()
            .unwrap()
            .registered
            .remove(path)
            .map(|_| ())
            .ok_or_else(|| notify::Error::watch_not_found().add_path(path.to_owned()))
    }

    fn kind() -> notify::WatcherKind {
        notify::WatcherKind::NullWatcher
    }
}

pub(super) fn git(root: &Path, arguments: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["-c", "commit.gpgsign=false"])
        .args(arguments)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .unwrap();
    assert!(output.status.success(), "{arguments:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn fixture_handle() -> Handle {
    Handle::idle(Weak::new())
}

pub(super) fn wait_until(timeout_message: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ready() {
        assert!(Instant::now() < deadline, "{timeout_message}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

pub(super) fn complete_scan(scanner: &mut Scanner, handle: &Handle) {
    complete_scan_at(scanner, handle, now_unix_ms());
}

/// Completes a scan as if at `now_unix_ms`, so a fixture made just now can
/// stand for worktrees nobody has touched for a while.
fn complete_scan_at(scanner: &mut Scanner, handle: &Handle, now_unix_ms: u64) {
    scanner.dispatch(handle);
    assert_eq!(handle.0.jobs.state.lock().unwrap().queue.len(), 1);
    let job = handle.0.jobs.next().unwrap();
    let result = scan::scan(scan::Input {
        id: job.id,
        repository: &job.repository,
        previous: job.previous.as_deref(),
        change: &job.change,
        full: job.full,
        in_use: &job.in_use,
        hints: &job.hints,
        now_unix_ms,
        cancellation: &handle.0.cancellation,
    });
    assert!(result.is_ok(), "real Git scan: {result:?}");
    handle.publish(job, result);
}

fn coverage(scanner: &mut Scanner, handle: &Handle, id: ProjectId, expected: bool) {
    let monitor = scanner.monitor.as_ref().unwrap();
    let mut registration = None;
    wait_until("watch registration did not settle", || {
        registration = monitor.pending_registration_for_test(id);
        registration.is_some()
    });
    let (covered, error) = registration.unwrap();
    assert_eq!(covered, expected, "watch registration reported {error:?}");
    scanner.drain(handle);
    assert_eq!(
        handle.shared().projects.values().next().unwrap().covered,
        expected
    );
}

#[test]
fn the_first_registration_rereads_only_worktrees_that_may_have_moved_since_the_scan() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("repository");
    std::fs::create_dir(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["config", "user.name", "Watch fixture"]);
    git(&root, &["config", "user.email", "watch@example.invalid"]);
    std::fs::write(root.join("README"), "tracked\n").unwrap();
    git(&root, &["add", "README"]);
    // A submodule keeps a checkout counted as unwatched although its files
    // are, because nothing watches inside the submodule.
    let submodule = format!("160000,{},submodule", "1".repeat(40));
    git(&root, &["update-index", "--add", "--cacheinfo", &submodule]);
    std::fs::create_dir(root.join("submodule")).unwrap();
    git(&root, &["commit", "-qm", "fixture"]);
    let [idle, staged, committed] = ["idle", "staged", "committed"].map(|name| {
        let path = directory.path().join(name);
        let arguments = ["worktree", "add", "-q", "-b", name];
        git(&root, &[&arguments[..], &[path.to_str().unwrap()]].concat());
        path.canonicalize().unwrap()
    });
    let root = root.canonicalize().unwrap();
    let repository = root.join(".git");
    let handle = fixture_handle();
    let project = handle.shared().track(&repository, "fixture", 0, None).id;
    let mut scanner = Scanner {
        monitor: Some(WatchFixture::default().start(|| {})),
        ..Scanner::default()
    };
    let later = now_unix_ms() + crate::work::ACTIVE_WINDOW_MS + 1;
    complete_scan_at(&mut scanner, &handle, later);
    let read = |path: &Path| {
        handle.shared().projects[&repository]
            .local
            .as_ref()
            .unwrap()
            .worktrees
            .iter()
            .find(|worktree| worktree.path == path)
            .unwrap()
            .clone()
    };
    let paths = [&root, &idle, &staged, &committed];
    let before = paths.map(|path| read(path));
    assert!(
        before
            .iter()
            .all(|worktree| worktree.dirty.as_ref().unwrap().paths == 0)
    );

    // The board asks for the files of the project's own checkout only.
    for path in [&root, &idle, &staged] {
        std::fs::write(path.join("README"), "edited before registration\n").unwrap();
    }
    git(&staged, &["add", "README"]);
    git(
        &committed,
        &["commit", "-q", "--allow-empty", "-m", "moved"],
    );
    scanner.configure(&handle);
    coverage(&mut scanner, &handle, project, false);
    assert_eq!(
        handle.shared().projects[&repository].unwatched,
        Some(before.iter().map(|worktree| worktree.id).collect())
    );
    let rescan = |scanner: &mut Scanner| {
        handle
            .shared()
            .projects
            .get_mut(&repository)
            .unwrap()
            .last_scan = Some(Instant::now() - SCAN_SPACING);
        complete_scan_at(scanner, &handle, later);
    };
    rescan(&mut scanner);
    let after = paths.map(|path| read(path));
    let dirty = |worktree: &scan::Worktree| worktree.dirty.as_ref().unwrap().paths;
    assert_eq!(after.each_ref().map(dirty), [1, 0, 1, 0]);
    let read_again: Vec<_> = std::iter::zip(&before, &after)
        .map(|(before, after)| after.status_read_at > before.status_read_at)
        .collect();
    assert_eq!(read_again, [true, false, true, true]);

    // The board reads what it can't have seen once someone looks at it, and
    // not what it has only just read.
    assert!(!handle.shared().read_stale(steady_now()));
    assert!(handle.shared().read_stale(steady_now() + STALE_SOONEST));
    rescan(&mut scanner);
    assert_eq!(dirty(&read(&idle)), 1);
}

#[test]
fn uncovered_periodic_scans_retry_native_watches_without_a_topology_event() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("repository");
    std::fs::create_dir(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["config", "user.name", "Watch fixture"]);
    git(&root, &["config", "user.email", "watch@example.invalid"]);
    std::fs::write(root.join("README"), "tracked\n").unwrap();
    git(&root, &["add", "README"]);
    git(&root, &["commit", "-qm", "fixture"]);
    let oid = git(&root, &["rev-parse", "HEAD"]);
    let root = root.canonicalize().unwrap();
    let repository = root.join(".git");
    let handle = fixture_handle();
    let id = handle.shared().track(&repository, "fixture", 0, None).id;
    let watcher = WatchFixture::with_quota_refusal(repository.join("refs"));
    let signal = Arc::downgrade(&handle.0);
    let monitor = watcher.start(move || {
        if let Some(inner) = signal.upgrade() {
            inner.scanner.notify();
        }
    });
    let mut scanner = Scanner {
        monitor: Some(monitor),
        ..Scanner::default()
    };
    complete_scan(&mut scanner, &handle);
    let original = handle.shared().projects[&repository]
        .local
        .as_ref()
        .unwrap()
        .plan
        .clone()
        .unwrap();
    scanner.configure(&handle);
    coverage(&mut scanner, &handle, id, false);
    assert_eq!(watcher.attempts(), 1);
    assert!(
        handle.shared().projects[&repository].watch_recoverable,
        "a native quota refusal may recover on a later registration"
    );
    // configure only signals the monitor thread, so judge a wrongly issued
    // reconfiguration by the scanner's own record, not by watch attempts that
    // may not have happened yet.
    let configured = |scanner: &Scanner| {
        let configured = &scanner.configured[&id];
        (configured.scan, configured.attempted)
    };

    // Initial registration can request one reconciliation scan. Its unchanged
    // plan and all ordinary coordinator wakes stay inside the retry backoff.
    handle
        .shared()
        .projects
        .get_mut(&repository)
        .unwrap()
        .last_scan = Some(Instant::now() - SCAN_SPACING);
    complete_scan(&mut scanner, &handle);
    let before = configured(&scanner);
    for _ in 0..100 {
        scanner.configure(&handle);
    }
    assert_eq!(configured(&scanner), before);
    assert_eq!(watcher.attempts(), 1);

    // Advance only the existing scheduler's timestamps, avoiding a real
    // two-minute sleep. dispatch generates the real fallback poll, the worker
    // runs Git, and publish keeps an unchanged watch plan.
    let poll = |scanner: &mut Scanner| {
        {
            let mut shared = handle.shared();
            let tracked = shared.projects.get_mut(&repository).unwrap();
            tracked.last_scan = Some(Instant::now() - IDLE_POLL);
            let mut local = (**tracked.local.as_ref().unwrap()).clone();
            local.listed_at = Some(Instant::now() - IDLE_POLL);
            tracked.local = Some(Arc::new(local));
        }
        scanner.configured.get_mut(&id).unwrap().attempted = Instant::now() - ACTIVE_POLL;
        complete_scan(scanner, &handle);
        assert_eq!(
            &original,
            handle.shared().projects[&repository]
                .local
                .as_ref()
                .unwrap()
                .plan
                .as_ref()
                .unwrap()
        );
        scanner.configure(&handle);
    };
    poll(&mut scanner);
    coverage(&mut scanner, &handle, id, false);
    assert_eq!(watcher.attempts(), 2);

    // Capacity can return in an unrelated process with no Git event here.
    // A completed fallback poll alone must retry and acknowledge coverage.
    watcher.allow_registration();
    let before = configured(&scanner);
    for _ in 0..100 {
        scanner.configure(&handle);
    }
    assert_eq!(configured(&scanner), before);
    assert_eq!(watcher.attempts(), 2);
    poll(&mut scanner);
    coverage(&mut scanner, &handle, id, true);
    assert_eq!(watcher.attempts(), 3);

    // Metadata events now reach Work, and the next real scan makes the
    // new branch current. The fixture never manually reconfigures the monitor.
    let recovered = repository.join("refs/heads/recovered");
    std::fs::write(&recovered, format!("{oid}\n")).unwrap();
    watcher.emit(EventKind::Create(CreateKind::File), recovered);
    scanner.drain(&handle);
    assert!(
        handle.shared().projects[&repository]
            .pending
            .as_ref()
            .is_some_and(|change| change.references)
    );
    handle
        .shared()
        .projects
        .get_mut(&repository)
        .unwrap()
        .last_scan = Some(Instant::now() - SCAN_SPACING);
    complete_scan(&mut scanner, &handle);
    assert!(
        handle.shared().projects[&repository]
            .local
            .as_ref()
            .unwrap()
            .branch_names
            .contains("recovered")
    );
    let before = configured(&scanner);
    scanner.configure(&handle);
    assert_eq!(
        configured(&scanner).0,
        before.0,
        "a covered project's new scan does not reconfigure the monitor"
    );
    assert_eq!(
        watcher.attempts(),
        3,
        "healthy plans retain their registrations"
    );
}

#[test]
fn an_unwatched_change_is_read_while_a_watched_worktree_keeps_changing() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("repository");
    let linked = directory.path().join("linked");
    std::fs::create_dir(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["config", "user.name", "Watch fixture"]);
    git(&root, &["config", "user.email", "watch@example.invalid"]);
    std::fs::write(root.join("README"), "tracked\n").unwrap();
    git(&root, &["add", "README"]);
    git(&root, &["commit", "-qm", "fixture"]);
    git(
        &root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "linked",
            linked.to_str().unwrap(),
        ],
    );
    let repository = root.canonicalize().unwrap().join(".git");
    let handle = fixture_handle();
    handle.shared().track(&repository, "fixture", 0, None);
    let mut scanner = Scanner {
        monitor: None,
        ..Scanner::default()
    };
    complete_scan(&mut scanner, &handle);
    let (primary, unwatched) = {
        let shared = handle.shared();
        let tracked = &shared.projects[&repository];
        assert!(!tracked.covered);
        let local = tracked.local.as_ref().unwrap();
        assert_eq!(local.worktrees.len(), 2);
        (
            local
                .worktrees
                .iter()
                .find(|worktree| worktree.primary)
                .unwrap()
                .id,
            local
                .worktrees
                .iter()
                .find(|worktree| !worktree.primary)
                .unwrap()
                .clone(),
        )
    };
    assert_eq!(unwatched.dirty.as_ref().unwrap().paths, 0);
    std::fs::write(linked.join("unwatched-change"), "new file\n").unwrap();

    for pass in 0..3 {
        std::fs::write(root.join("watched-change"), format!("edit {pass}\n")).unwrap();
        {
            let mut shared = handle.shared();
            let tracked = shared.projects.get_mut(&repository).unwrap();
            tracked.pending = Some(git_watch::Change {
                worktrees: BTreeSet::from([primary]),
                ..git_watch::Change::default()
            });
            tracked.last_scan = Some(Instant::now() - SCAN_SPACING);
        }
        complete_scan(&mut scanner, &handle);
        let shared = handle.shared();
        let linked = shared.projects[&repository]
            .local
            .as_ref()
            .unwrap()
            .worktrees
            .iter()
            .find(|worktree| worktree.id == unwatched.id)
            .unwrap();
        assert_eq!(linked.dirty, unwatched.dirty);
        assert_eq!(linked.status_read_at, unwatched.status_read_at);
    }

    {
        let mut shared = handle.shared();
        let tracked = shared.projects.get_mut(&repository).unwrap();
        assert!(tracked.pending.is_none());
        let mut local = (**tracked.local.as_ref().unwrap()).clone();
        local
            .worktrees
            .iter_mut()
            .find(|worktree| worktree.id == unwatched.id)
            .unwrap()
            .status_read_at = Some(Instant::now() - IDLE_POLL);
        tracked.local = Some(Arc::new(local));
        tracked.last_scan = Some(Instant::now() - SCAN_SPACING);
    }
    complete_scan(&mut scanner, &handle);
    let shared = handle.shared();
    let linked = shared.projects[&repository]
        .local
        .as_ref()
        .unwrap()
        .worktrees
        .iter()
        .find(|worktree| worktree.id == unwatched.id)
        .unwrap();
    assert_eq!(linked.dirty.as_ref().unwrap().paths, 1);
}

/// The regression test for an idle daemon: with Git's bookkeeping watched,
/// nothing is due however long it waits, and a Git event in one idle
/// worktree reads that worktree's status alone, without listing the
/// worktrees or reading the refs again.
#[test]
fn an_idle_board_runs_no_git_and_an_event_reads_only_its_worktree() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("repository");
    std::fs::create_dir(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["config", "user.name", "Watch fixture"]);
    git(&root, &["config", "user.email", "watch@example.invalid"]);
    std::fs::write(root.join("README"), "tracked\n").unwrap();
    git(&root, &["add", "README"]);
    git(&root, &["commit", "-qm", "fixture"]);
    let linked = (0..12)
        .map(|index| {
            let path = directory.path().join(format!("w{index}"));
            git(
                &root,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    &format!("w{index}"),
                    path.to_str().unwrap(),
                ],
            );
            path.canonicalize().unwrap()
        })
        .collect::<Vec<_>>();
    let repository = root.canonicalize().unwrap().join(".git");
    let handle = fixture_handle();
    let id = handle.shared().track(&repository, "fixture", 0, None).id;
    let monitor = {
        let signal = Arc::downgrade(&handle.0);
        git_watch::Monitor::start(move || {
            if let Some(inner) = signal.upgrade() {
                inner.scanner.notify();
            }
        })
        .unwrap()
    };
    let mut scanner = Scanner {
        monitor: Some(monitor),
        ..Scanner::default()
    };
    let local = |handle: &Handle| handle.shared().projects[&repository].local.clone().unwrap();
    let worktree = |local: &scan::Local, path: &Path| {
        local
            .worktrees
            .iter()
            .find(|worktree| worktree.path == path)
            .unwrap()
            .clone()
    };
    // The worktrees were made just now; scans as of a day later find them
    // idle, so only Git's bookkeeping is watched in them.
    let later = now_unix_ms() + 24 * 60 * 60 * 1000;
    let rescan = |scanner: &mut Scanner| {
        handle
            .shared()
            .projects
            .get_mut(&repository)
            .unwrap()
            .last_scan = Some(Instant::now() - SCAN_SPACING);
        complete_scan_at(scanner, &handle, later);
        scanner.configure(&handle);
    };
    // Waits for the watcher to report something for the project, and takes
    // it.
    let drained = |scanner: &mut Scanner, until: &dyn Fn(&Tracked) -> bool| {
        wait_until("native watch event did not arrive", || {
            scanner.drain(&handle);
            until(&handle.shared().projects[&repository])
        });
    };

    complete_scan_at(&mut scanner, &handle, later);
    scanner.configure(&handle);
    coverage(&mut scanner, &handle, id, true);
    // The registration asks for one read of what it now watches.
    if handle.shared().projects[&repository].pending.is_some() {
        rescan(&mut scanner);
    }
    {
        let shared = handle.shared();
        let tracked = &shared.projects[&repository];
        let unwatched = tracked.unwatched.as_ref().expect("bookkeeping is watched");
        let local = tracked.local.as_ref().unwrap();
        for path in &linked {
            assert!(
                unwatched.contains(&worktree(local, path).id),
                "an idle linked worktree's files are not watched"
            );
        }
        assert!(
            !unwatched.contains(&local.worktrees[0].id),
            "the primary's are"
        );
    }

    // Idle: the daemon's own status reads take no optional locks, so they
    // wake nothing, and no poll comes due however long it waits.
    std::thread::sleep(Duration::from_millis(300));
    scanner.drain(&handle);
    let mut shared = handle.shared();
    assert!(shared.projects[&repository].pending.is_none());
    assert_eq!(shared.until_scan(Instant::now()), None);
    shared.queue_polls(Instant::now() + Duration::from_secs(7 * 24 * 60 * 60));
    assert!(shared.projects[&repository].pending.is_none());
    drop(shared);

    // Staging in an idle worktree is a Git event for it alone. Its scan reads
    // that worktree, and not the worktree list or the refs.
    let before = local(&handle);
    std::fs::write(linked[7].join("README"), "staged\n").unwrap();
    git(&linked[7], &["add", "README"]);
    drained(&mut scanner, &|tracked| {
        tracked
            .pending
            .as_ref()
            .is_some_and(|change| !change.worktrees.is_empty())
    });
    {
        let shared = handle.shared();
        let change = shared.projects[&repository].pending.clone().unwrap();
        assert_eq!(
            change.worktrees,
            BTreeSet::from([worktree(&before, &linked[7]).id])
        );
        assert!(!change.topology && !change.references);
    }
    rescan(&mut scanner);
    let after = local(&handle);
    assert_eq!(after.listed_at, before.listed_at, "the list was not read");
    for path in &linked {
        let (was, now) = (worktree(&before, path), worktree(&after, path));
        if *path == linked[7] {
            assert_eq!(now.dirty.as_ref().unwrap().paths, 1);
            assert!(now.status_read_at > was.status_read_at);
        } else {
            assert_eq!(now.status_read_at, was.status_read_at, "{path:?} was read");
        }
    }

    // A session in a worktree has its files watched, so an edit there with
    // nothing staged arrives as an event.
    {
        let mut shared = handle.shared();
        shared.in_use = Arc::new(BTreeSet::from([linked[3].clone()]));
        shared
            .projects
            .get_mut(&repository)
            .unwrap()
            .pending
            .get_or_insert_with(Default::default);
    }
    rescan(&mut scanner);
    let in_use = worktree(&local(&handle), &linked[3]).id;
    // The worktree with a staged change has its files watched too, within
    // the budget: an agent elsewhere may be editing it by path.
    let changed = worktree(&local(&handle), &linked[7]).id;
    drained(&mut scanner, &|tracked| {
        tracked
            .unwatched
            .as_ref()
            .is_some_and(|unwatched| !unwatched.contains(&in_use) && !unwatched.contains(&changed))
    });
    let idle = worktree(&local(&handle), &linked[5]).id;
    assert!(
        handle.shared().projects[&repository]
            .unwatched
            .as_ref()
            .unwrap()
            .contains(&idle),
        "an idle one's still are not"
    );
    // Gaining file watches asks for one read.
    if handle.shared().projects[&repository].pending.is_some() {
        rescan(&mut scanner);
    }
    std::fs::write(linked[3].join("README"), "edited\n").unwrap();
    drained(&mut scanner, &|tracked| {
        tracked
            .pending
            .as_ref()
            .is_some_and(|change| change.worktrees.contains(&in_use))
    });
    rescan(&mut scanner);
    assert_eq!(
        worktree(&local(&handle), &linked[3])
            .dirty
            .as_ref()
            .unwrap()
            .paths,
        1
    );
}

/// Removing a worktree takes a watched directory away, and the project counts
/// as unwatched until its watches are registered again. Nothing happened in
/// the others meanwhile, and a project can have a thousand of them.
#[test]
fn removing_a_worktree_reads_no_idle_one_again() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("repository");
    std::fs::create_dir(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["config", "user.name", "Watch fixture"]);
    git(&root, &["config", "user.email", "watch@example.invalid"]);
    std::fs::write(root.join("README"), "tracked\n").unwrap();
    git(&root, &["add", "README"]);
    git(&root, &["commit", "-qm", "fixture"]);
    let [removed, idle] = ["removed", "idle"].map(|name| {
        let path = directory.path().join(name);
        let arguments = ["worktree", "add", "-q", "-b", name];
        git(&root, &[&arguments[..], &[path.to_str().unwrap()]].concat());
        path.canonicalize().unwrap()
    });
    let root = root.canonicalize().unwrap();
    let repository = root.join(".git");
    let handle = fixture_handle();
    let project = handle.shared().track(&repository, "fixture", 0, None).id;
    let watcher = WatchFixture::default();
    let mut scanner = Scanner {
        monitor: Some(watcher.start(|| {})),
        ..Scanner::default()
    };
    // Late enough that nobody has worked in the worktrees for a while, so
    // only the project's own checkout has its files watched.
    let later = now_unix_ms() + crate::work::ACTIVE_WINDOW_MS + 1;
    let rescan = |scanner: &mut Scanner| {
        handle
            .shared()
            .projects
            .get_mut(&repository)
            .unwrap()
            .last_scan = Some(Instant::now() - SCAN_SPACING);
        complete_scan_at(scanner, &handle, later);
    };
    rescan(&mut scanner);
    scanner.configure(&handle);
    coverage(&mut scanner, &handle, project, true);
    rescan(&mut scanner);
    let long_ago = Instant::now() - 2 * IDLE_POLL;
    {
        let mut shared = handle.shared();
        let tracked = shared.projects.get_mut(&repository).unwrap();
        let local = Arc::make_mut(tracked.local.as_mut().unwrap());
        local.listed_at = Some(long_ago);
        for worktree in &mut local.worktrees {
            worktree.status_read_at = Some(long_ago);
        }
    }
    let read_again = || {
        let shared = handle.shared();
        let local = shared.projects[&repository].local.as_ref().unwrap();
        local
            .worktrees
            .iter()
            .filter(|worktree| worktree.status_read_at > Some(long_ago))
            .map(|worktree| worktree.path.clone())
            .collect::<Vec<_>>()
    };
    let listed = || {
        let shared = handle.shared();
        let local = shared.projects[&repository].local.as_ref().unwrap();
        local
            .worktrees
            .iter()
            .map(|worktree| worktree.path.clone())
            .collect::<Vec<_>>()
    };

    git(&root, &["worktree", "remove", removed.to_str().unwrap()]);
    watcher.emit(
        EventKind::Remove(RemoveKind::Folder),
        repository.join("worktrees/removed"),
    );
    scanner.drain(&handle);
    assert!(handle.shared().projects[&repository].unwatched.is_none());
    rescan(&mut scanner);
    assert_eq!(listed(), [root.clone(), idle]);
    assert!(
        read_again().is_empty(),
        "removing an unrelated linked worktree does not re-read surviving worktrees"
    );

    scanner.configure(&handle);
    coverage(&mut scanner, &handle, project, true);
    rescan(&mut scanner);
    assert!(read_again().is_empty());
}

/// The index names a folder whether or not it is there, so the plan reads the
/// same once a deleted one is back. It has to be watched again all the same.
#[test]
fn a_tracked_folder_that_comes_back_is_watched_again() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("repository");
    let folder = root.join("src");
    std::fs::create_dir_all(&folder).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["config", "user.name", "Watch fixture"]);
    git(&root, &["config", "user.email", "watch@example.invalid"]);
    std::fs::write(folder.join("lib.rs"), "tracked\n").unwrap();
    git(&root, &["add", "src"]);
    git(&root, &["commit", "-qm", "fixture"]);
    let root = root.canonicalize().unwrap();
    let folder = root.join("src");
    let repository = root.join(".git");
    let handle = fixture_handle();
    let id = handle.shared().track(&repository, "fixture", 0, None).id;
    let watcher = WatchFixture::default();
    let mut scanner = Scanner {
        monitor: Some(watcher.start(|| {})),
        ..Scanner::default()
    };
    // Scans and hands over the plan, and says whether it was registered.
    let rescan = |scanner: &mut Scanner| {
        handle
            .shared()
            .projects
            .get_mut(&repository)
            .unwrap()
            .last_scan = Some(Instant::now() - SCAN_SPACING);
        let before = scanner.configured.get(&id).map(|last| last.attempted);
        complete_scan(scanner, &handle);
        scanner.configure(&handle);
        scanner.configured.get(&id).map(|last| last.attempted) != before
    };
    assert!(rescan(&mut scanner));
    coverage(&mut scanner, &handle, id, true);
    assert!(watcher.watches(&folder));
    if handle.shared().projects[&repository].pending.is_some() {
        assert!(!rescan(&mut scanner));
    }

    std::fs::remove_dir_all(&folder).unwrap();
    watcher.emit(EventKind::Remove(RemoveKind::Folder), folder.clone());
    scanner.drain(&handle);
    assert!(!handle.shared().projects[&repository].covered);
    scanner.configured.get_mut(&id).unwrap().attempted = Instant::now() - ACTIVE_POLL;
    assert!(rescan(&mut scanner));
    coverage(&mut scanner, &handle, id, true);
    assert!(!watcher.watches(&folder));
    if handle.shared().projects[&repository].pending.is_some() {
        assert!(!rescan(&mut scanner));
    }

    std::fs::create_dir(&folder).unwrap();
    std::fs::write(folder.join("lib.rs"), "tracked\n").unwrap();
    watcher.emit(EventKind::Create(CreateKind::Folder), folder.clone());
    scanner.drain(&handle);
    assert!(rescan(&mut scanner));
    coverage(&mut scanner, &handle, id, true);
    assert!(watcher.watches(&folder));
    if handle.shared().projects[&repository].pending.is_some() {
        assert!(!rescan(&mut scanner));
    }

    // Git writes the index far more often than folders come and go.
    watcher.emit(
        EventKind::Create(CreateKind::File),
        repository.join("index"),
    );
    scanner.drain(&handle);
    assert!(
        handle.shared().projects[&repository]
            .pending
            .as_ref()
            .is_some_and(|change| change.membership)
    );
    assert!(!rescan(&mut scanner));
}

/// One checkout that can't be planned keeps the project's last plan, which
/// knows nothing of a worktree made since.
#[test]
fn a_worktree_made_while_another_cannot_be_planned_is_polled() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("repository");
    std::fs::create_dir(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["config", "user.name", "Watch fixture"]);
    git(&root, &["config", "user.email", "watch@example.invalid"]);
    std::fs::write(root.join("README"), "tracked\n").unwrap();
    git(&root, &["add", "README"]);
    git(&root, &["commit", "-qm", "fixture"]);
    let add = |name: &str| {
        let path = directory.path().join(name);
        let arguments = ["worktree", "add", "-q", "-b", name];
        git(&root, &[&arguments[..], &[path.to_str().unwrap()]].concat());
        path.canonicalize().unwrap()
    };
    let broken = add("broken");
    let repository = root.canonicalize().unwrap().join(".git");
    let handle = fixture_handle();
    let id = handle.shared().track(&repository, "fixture", 0, None).id;
    let mut scanner = Scanner {
        monitor: Some(WatchFixture::default().start(|| {})),
        ..Scanner::default()
    };
    complete_scan(&mut scanner, &handle);
    scanner.configure(&handle);
    coverage(&mut scanner, &handle, id, true);

    std::fs::write(
        broken.join(".git"),
        "gitdir: /nonexistent/cagents-work-scan\n",
    )
    .unwrap();
    let made = add("made");
    {
        let mut shared = handle.shared();
        let tracked = shared.projects.get_mut(&repository).unwrap();
        let broken = tracked
            .local
            .iter()
            .flat_map(|local| &local.worktrees)
            .find(|worktree| worktree.path == broken)
            .unwrap()
            .id;
        tracked.pending = Some(git_watch::Change {
            worktrees: BTreeSet::from([broken]),
            topology: true,
            membership: true,
            ..git_watch::Change::default()
        });
        tracked.last_scan = Some(Instant::now() - SCAN_SPACING);
    }
    complete_scan(&mut scanner, &handle);

    let mut shared = handle.shared();
    Arc::make_mut(&mut shared.session_activity).insert(made.clone(), now_unix_ms());
    let tracked = &shared.projects[&repository];
    let local = tracked.local.as_ref().unwrap();
    assert!(local.plan_error.is_some());
    let made = local
        .worktrees
        .iter()
        .find(|worktree| worktree.path == made)
        .unwrap()
        .id;
    assert!(!tracked.unwatched.as_ref().unwrap().contains(&made));
    let later = Instant::now() + STALE_SOONEST.max(ACTIVE_POLL);
    assert!(shared.next_poll(tracked).is_some_and(|due| due <= later));
    assert!(
        shared
            .due_polls(tracked, later)
            .unwrap()
            .worktrees
            .contains(&made)
    );
    assert!(shared.read_stale(steady_now() + STALE_SOONEST));
    assert_eq!(
        shared.projects[&repository]
            .pending
            .as_ref()
            .map(|change| change.worktrees.clone()),
        Some(BTreeSet::from([made]))
    );
}

/// Adding a brand-new untracked file to a watched worktree without touching
/// any tracked file or Git metadata updates its dirty status on the Work board.
#[test]
fn adding_an_untracked_file_to_a_watched_worktree_updates_its_board_status() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("repository");
    std::fs::create_dir(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["config", "user.name", "Watch fixture"]);
    git(&root, &["config", "user.email", "watch@example.invalid"]);
    std::fs::write(root.join("README"), "tracked\n").unwrap();
    git(&root, &["add", "README"]);
    git(&root, &["commit", "-qm", "fixture"]);
    let linked = directory.path().join("linked");
    git(
        &root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "linked",
            linked.to_str().unwrap(),
        ],
    );
    let root = root.canonicalize().unwrap();
    let linked = linked.canonicalize().unwrap();
    let repository = root.join(".git");
    let handle = fixture_handle();
    let id = handle.shared().track(&repository, "fixture", 0, None).id;
    let watcher = WatchFixture::default();
    let mut scanner = Scanner {
        monitor: Some(watcher.start(|| {})),
        ..Scanner::default()
    };
    let later = now_unix_ms() + crate::work::ACTIVE_WINDOW_MS + 1;
    let rescan = |scanner: &mut Scanner| {
        handle
            .shared()
            .projects
            .get_mut(&repository)
            .unwrap()
            .last_scan = Some(Instant::now() - SCAN_SPACING);
        complete_scan_at(scanner, &handle, later);
    };
    complete_scan_at(&mut scanner, &handle, later);
    scanner.configure(&handle);
    coverage(&mut scanner, &handle, id, true);
    if handle.shared().projects[&repository].pending.is_some() {
        rescan(&mut scanner);
    }

    let before = handle.shared().projects[&repository].local.clone().unwrap();
    let primary_id = before
        .worktrees
        .iter()
        .find(|worktree| worktree.path == root)
        .unwrap()
        .id;
    let linked_before = before
        .worktrees
        .iter()
        .find(|worktree| worktree.path == linked)
        .unwrap()
        .clone();
    assert_eq!(before.worktrees[0].dirty.as_ref().unwrap().paths, 0);

    // Create an untracked file in the watched primary checkout without editing
    // any tracked file or touching .git.
    let new_file = root.join("brand-new.txt");
    std::fs::write(&new_file, "untracked\n").unwrap();
    watcher.emit(EventKind::Create(CreateKind::File), new_file);
    scanner.drain(&handle);
    {
        let shared = handle.shared();
        let pending = shared.projects[&repository]
            .pending
            .as_ref()
            .expect("untracked event should queue a scan");
        assert!(pending.untracked_only());
        assert_eq!(pending.untracked, BTreeSet::from([primary_id]));
    }
    rescan(&mut scanner);

    let after = handle.shared().projects[&repository].local.clone().unwrap();
    let primary_after = after
        .worktrees
        .iter()
        .find(|worktree| worktree.path == root)
        .unwrap();
    let linked_after = after
        .worktrees
        .iter()
        .find(|worktree| worktree.path == linked)
        .unwrap();
    assert_eq!(primary_after.dirty.as_ref().unwrap().paths, 1);
    assert_eq!(
        linked_after.status_read_at, linked_before.status_read_at,
        "sibling worktrees are not re-read for another worktree's untracked file"
    );
}
