use super::{census::Directory, *};
use cagents::fs_watch::filesystem::magic;
use notify::event::{DataChange, ModifyKind};
use std::time::{Duration, Instant};

fn census(files: &[&str]) -> Census {
    census_beside([], files)
}

/// A census of `files`, read while `known` ones are held.
fn census_beside<'a>(known: impl IntoIterator<Item = &'a Census>, files: &[&str]) -> Census {
    Census::new(
        files.iter().map(|file| file.as_bytes()),
        false,
        &mut Directories::of(known),
    )
}

/// The directories in which `worktree` tracks files, each before those in it.
fn directories(worktree: &Worktree) -> Vec<PathBuf> {
    let root = worktree.census.root.as_deref();
    let mut next = Vec::from_iter(root.map(|root| (worktree.root.clone(), root)));
    let mut found = Vec::new();
    while let Some((path, directory)) = next.pop() {
        let inside = directory.directories();
        next.extend(inside.map(|(name, inside)| (path.join(name), inside)));
        found.push(path);
    }
    found
}

/// Whether both censuses are one in memory.
fn share(first: &Census, second: &Census) -> bool {
    match (&first.root, &second.root) {
        (Some(first), Some(second)) => Arc::ptr_eq(first, second),
        _ => false,
    }
}

fn project(root: &Path) -> Project {
    let first = root.join("first");
    let linked = root.join("linked");
    let common = first.join(".git");
    let census = census(&["src/main.rs"]);
    Project {
        id: ProjectId::new(),
        common_dir: common.clone(),
        administration: None,
        baseline_generation: 0,
        polling: None,
        worktrees: vec![
            Worktree {
                id: WorktreeId::new(),
                root: first,
                git_dir: common.clone(),
                metadata: WorktreeMetadata::default(),
                interest: Interest::default(),
                census: census.clone(),
                index: None,
                polling: None,
            },
            Worktree {
                id: WorktreeId::new(),
                root: linked,
                git_dir: common.join("worktrees/linked"),
                metadata: WorktreeMetadata::default(),
                interest: Interest::default(),
                census,
                index: None,
                polling: None,
            },
        ],
        unavailable_checkouts: BTreeMap::new(),
    }
}

impl Project {
    /// What `event` changed, taking a configuration write to be a shared one.
    fn change(&self, event: &Event) -> Option<Change> {
        self.changed_by(event, || Moved::Shared)
    }
}

#[test]
fn linked_administration_watches_checkout_state_without_reflogs() {
    let directory = tempfile::tempdir().unwrap();
    let mut project = project(directory.path());
    let linked = &mut project.worktrees[1];
    let incomplete = project.common_dir.join("worktrees/unfinished");
    for path in [
        incomplete.join("logs"),
        linked.git_dir.join("logs"),
        linked.git_dir.join("refs/bisect"),
        linked.git_dir.join("rebase-merge"),
    ] {
        std::fs::create_dir_all(path).unwrap();
    }
    linked.metadata = WorktreeMetadata::read(&linked.git_dir).unwrap();
    let linked = linked.git_dir.clone();
    project.administration =
        LinkedAdministration::read(&project.common_dir, &project.worktrees).unwrap();
    let paths = project.metadata_paths();

    for path in [
        project.common_dir.join("worktrees"),
        linked.clone(),
        incomplete,
    ] {
        assert_eq!(paths.get(&path), Some(&RecursiveMode::NonRecursive));
    }
    for name in ["refs", "rebase-merge"] {
        assert_eq!(
            paths.get(&linked.join(name)),
            Some(&RecursiveMode::Recursive)
        );
    }
    assert!(!paths.keys().any(|path| path.ends_with("logs")));
}

#[cfg(target_os = "linux")]
#[test]
fn acquiring_an_admin_watch_catches_up_worktree_and_operation_discovery() {
    let directory = tempfile::tempdir().unwrap();
    let mut project = project(directory.path());
    let linked = project.common_dir.join("worktrees");
    std::fs::create_dir_all(&linked).unwrap();
    project.worktrees.truncate(1);
    project.worktrees[0].interest = Interest::Metadata;
    project.worktrees[0].census = Census::default();
    project.administration =
        LinkedAdministration::read(&project.common_dir, &project.worktrees).unwrap();

    let (wake, events) = mpsc::sync_channel(1);
    let monitor = Monitor::start(move || {
        let _ = wake.try_send(());
    })
    .unwrap();
    let id = project.id;
    let wait = |predicate: fn(&Change) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if monitor.drain().get(&id).is_some_and(predicate) {
                return;
            }
            events
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap();
        }
    };
    monitor.configure(vec![Arc::new(project.clone())]);
    wait(|change| change.coverage == Some(true));

    let incomplete = linked.join("unfinished");
    std::fs::create_dir(&incomplete).unwrap();
    wait(|change| change.topology);
    project.administration =
        LinkedAdministration::read(&project.common_dir, &project.worktrees).unwrap();
    // Both writes land before anyone watches inside the new directory.
    std::fs::write(incomplete.join("HEAD"), "ref: refs/heads/topic\n").unwrap();
    std::fs::write(incomplete.join("gitdir"), "/elsewhere/.git\n").unwrap();
    monitor.configure(vec![Arc::new(project.clone())]);
    wait(|change| change.coverage == Some(true) && change.topology);

    // Later writes into an unfinished directory also trigger discovery.
    std::fs::write(incomplete.join("gitdir"), "/another-checkout/.git\n").unwrap();
    wait(|change| change.topology);

    // Git can also finish an entry before the first scan. Treat it as
    // known, then start an operation in the gap before registration.
    let known = linked.join("completed");
    std::fs::create_dir(&known).unwrap();
    wait(|change| change.topology);
    let known_id = WorktreeId::new();
    project.worktrees.push(Worktree {
        id: known_id,
        root: directory.path().join("separate-checkout"),
        metadata: WorktreeMetadata::read(&known).unwrap(),
        git_dir: known.clone(),
        ..project.worktrees[0].clone()
    });
    project.administration =
        LinkedAdministration::read(&project.common_dir, &project.worktrees).unwrap();
    std::fs::create_dir(known.join("rebase-merge")).unwrap();

    // An acquired watch must request this worktree even when its status
    // is otherwise current and the monitor has the same plan as before.
    let mut catch_up = Change::default();
    project.catch_up_administrative_watches(
        None,
        &BTreeMap::from([(
            known.clone(),
            RegisteredPath {
                identity: directory_identity(&known).unwrap().unwrap(),
                acquired: true,
                mode: RecursiveMode::NonRecursive,
            },
        )]),
        &mut catch_up,
    );
    assert_eq!(catch_up.worktrees, BTreeSet::from([known_id]));
    monitor.configure(vec![Arc::new(project)]);
    wait(|change| change.coverage == Some(true) && change.topology && change.membership);
}

#[test]
fn status_read_dates_the_result_and_rejects_an_index_modified_during_the_read() {
    let directory = tempfile::tempdir().unwrap();
    let git_dir = directory.path().join(".git");
    std::fs::create_dir(&git_dir).unwrap();
    std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    let index = git_dir.join("index");
    let replacement = git_dir.join("index.lock");
    let known_filesystem = Filesystem::of(&git_dir).unwrap().reports_rewrites();
    std::fs::write(&index, "before").unwrap();
    std::fs::write(&replacement, "after").unwrap();

    let (at, read) = StatusRead::read(directory.path(), || {
        std::fs::rename(&replacement, &index)?;
        Ok::<_, std::io::Error>(Instant::now())
    })
    .unwrap();
    assert!(read.completed_at >= at);
    assert!(read.metadata_changed(directory.path()));

    let (_, read) = StatusRead::read(directory.path(), || Ok::<_, ()>(())).unwrap();
    assert_eq!(read.metadata_changed(directory.path()), !known_filesystem);
    std::fs::remove_file(&index).unwrap();
    assert!(read.metadata_changed(directory.path()));

    let (_, missing_index) = StatusRead::read(directory.path(), || Ok::<_, ()>(())).unwrap();
    assert_eq!(
        missing_index.metadata_changed(directory.path()),
        !known_filesystem
    );
    std::fs::write(&index, "recreated").unwrap();
    assert!(missing_index.metadata_changed(directory.path()));

    let (_, read) = StatusRead::read(directory.path(), || Ok::<_, ()>(())).unwrap();
    std::fs::rename(&git_dir, directory.path().join("moved-git-dir")).unwrap();
    std::fs::write(&git_dir, "gitdir: moved-git-dir\n").unwrap();
    assert!(read.metadata_changed(directory.path()));
}

/// A checkout of `main` whose configuration is replaced as Git does it, by
/// renaming its lock into place.
struct Configured {
    root: tempfile::TempDir,
}

const CONFIGURED: &str = "[core]\n\tfileMode = true\n[branch \"main\"]\n\tremote = origin\n";

impl Configured {
    fn new(config: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join(".git")).unwrap();
        let checkout = Self { root };
        checkout.write("HEAD", "ref: refs/heads/main\n");
        checkout.write("index", "index");
        checkout.write("config", config);
        checkout
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.root.path().join(".git").join(name);
        let lock = path.with_extension("lock");
        std::fs::write(&lock, text).unwrap();
        std::fs::rename(&lock, &path).unwrap();
    }

    fn read(&self, during: impl FnOnce()) -> StatusRead {
        let ((), read) = StatusRead::read(self.root.path(), || {
            during();
            Ok::<_, ()>(())
        })
        .unwrap();
        read
    }

    fn needs_rescan(&self, read: &StatusRead) -> bool {
        StatusRead::needs_rescan(Some(read), self.root.path())
    }

    /// Whether this filesystem can keep a status read at all.
    fn keeps_reads(&self) -> bool {
        Filesystem::of(self.root.path()).unwrap().reports_rewrites()
    }
}

/// `CONFIGURED` once another branch has been given an upstream.
fn with_another_branch(config: &str) -> String {
    format!("{config}[branch \"other\"]\n\tremote = origin\n")
}

#[test]
fn a_rescan_rereads_a_checkout_only_for_settings_that_bear_on_it() {
    let checkout = Configured::new(CONFIGURED);
    let read = checkout.read(|| {});
    let other = with_another_branch(CONFIGURED);
    checkout.write("config", &other);
    assert_eq!(checkout.needs_rescan(&read), !checkout.keeps_reads());
    for (what, config) in [
        ("own", other.replacen("origin", "fork", 1)),
        (
            "own removed",
            with_another_branch("[core]\n\tfileMode = true\n"),
        ),
        ("shared", other.replace("true", "false")),
    ] {
        checkout.write("config", &config);
        assert!(checkout.needs_rescan(&read), "{what}");
    }
    // Back to what the status was read under.
    checkout.write("config", CONFIGURED);
    assert_eq!(checkout.needs_rescan(&read), !checkout.keeps_reads());

    // The settings do not excuse the index or the worktree's own file.
    checkout.write("config", &other);
    checkout.write("config.worktree", "[core]\n\tfileMode = false\n");
    assert!(checkout.needs_rescan(&read));
    let read = checkout.read(|| {});
    checkout.write("config", CONFIGURED);
    assert_eq!(checkout.needs_rescan(&read), !checkout.keeps_reads());
    checkout.write("index", "staged");
    assert!(checkout.needs_rescan(&read));
}

/// Another process has only the digest to go by, and must find the same.
#[test]
fn a_kept_status_holds_until_something_that_bears_on_it_moves() {
    let checkout = Configured::new(CONFIGURED);
    let read = checkout.read(|| {});
    assert_eq!(read.digest().is_some(), checkout.keeps_reads());
    let Some(digest) = read.digest() else {
        return;
    };
    let kept = StatusRead::kept(digest);
    assert!(!checkout.needs_rescan(&kept));
    assert_eq!(kept.digest(), Some(digest), "it can be kept once more");

    let other = with_another_branch(CONFIGURED);
    checkout.write("config", &other);
    assert!(!checkout.needs_rescan(&kept));
    for (what, config) in [
        ("own", other.replacen("origin", "fork", 1)),
        ("shared", other.replace("true", "false")),
        (
            "another file's",
            format!("{other}[include]\n\tpath = extra\n"),
        ),
    ] {
        checkout.write("config", &config);
        assert!(checkout.needs_rescan(&kept), "{what}");
    }
    checkout.write("config", CONFIGURED);
    assert!(!checkout.needs_rescan(&kept));

    checkout.write("config.worktree", "[core]\n\tfileMode = false\n");
    assert!(checkout.needs_rescan(&kept));
    std::fs::remove_file(checkout.root.path().join(".git/config.worktree")).unwrap();
    checkout.write("HEAD", "ref: refs/heads/other\n");
    assert!(checkout.needs_rescan(&kept));
    checkout.write("HEAD", "ref: refs/heads/main\n");
    assert!(!checkout.needs_rescan(&kept));
    checkout.write("index", "staged");
    assert!(checkout.needs_rescan(&kept));
}

/// Settings that can't be told are the same only in the same file.
#[test]
fn a_kept_status_whose_settings_cannot_be_told_goes_by_the_configuration_file() {
    let config = format!("[include]\n\tpath = extra\n{CONFIGURED}");
    let checkout = Configured::new(&config);
    let Some(digest) = checkout.read(|| {}).digest() else {
        assert!(!checkout.keeps_reads());
        return;
    };
    let kept = StatusRead::kept(digest);
    assert!(!checkout.needs_rescan(&kept));
    checkout.write("config", &config);
    assert!(checkout.needs_rescan(&kept));
}

#[test]
fn a_rescan_rereads_a_checkout_whose_settings_it_cannot_tell() {
    use std::os::unix::fs::PermissionsExt;

    // Another file may hold settings that nothing here compares.
    for include in [
        "[include]\n\tpath = extra\n",
        "[includeIf \"onbranch:main\"]\n\tpath = extra\n",
    ] {
        let config = format!("{include}{CONFIGURED}");
        let checkout = Configured::new(&config);
        let read = checkout.read(|| {});
        checkout.write("config", &with_another_branch(&config));
        assert!(checkout.needs_rescan(&read), "{include}");

        let checkout = Configured::new(CONFIGURED);
        checkout.write("config.worktree", include);
        let read = checkout.read(|| {});
        checkout.write("config", &with_another_branch(CONFIGURED));
        assert!(checkout.needs_rescan(&read), "{include}");
    }

    let checkout = Configured::new(CONFIGURED);
    let read = checkout.read(|| {});
    let other = with_another_branch(CONFIGURED);
    // Only another branch's settings differ, but the file is not whole.
    checkout.write("config", other.trim_end());
    assert!(checkout.needs_rescan(&read), "half-written");

    checkout.write("config", &other);
    let config = checkout.root.path().join(".git/config");
    std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o000)).unwrap();
    // Root reads it all the same.
    if std::fs::read(&config).is_err() {
        assert!(checkout.needs_rescan(&read), "unreadable");
    }
    std::fs::remove_file(&config).unwrap();
    assert!(checkout.needs_rescan(&read), "missing");

    // The new branch has the same settings, none, as the old one had.
    let checkout = Configured::new("[core]\n\tfileMode = true\n");
    let read = checkout.read(|| {});
    checkout.write("HEAD", "ref: refs/heads/topic\n");
    checkout.write(
        "config",
        &with_another_branch("[core]\n\tfileMode = true\n"),
    );
    assert!(checkout.needs_rescan(&read), "another branch checked out");
}

#[test]
fn a_rescan_rereads_a_checkout_whose_settings_changed_during_its_read() {
    let shared = CONFIGURED.replace("true", "false");
    let checkout = Configured::new(CONFIGURED);
    let read = checkout.read(|| checkout.write("config", &shared));
    assert!(checkout.needs_rescan(&read));
    // Git may have read the settings that have gone again. Another branch's
    // tell the file from the first one, which may have had the same inode.
    let restored = with_another_branch(CONFIGURED);
    checkout.write("config", &restored);
    assert!(checkout.needs_rescan(&read));

    checkout.write("config", CONFIGURED);
    let read = checkout.read(|| {
        checkout.write("config", &shared);
        checkout.write("config", &restored);
    });
    assert!(checkout.needs_rescan(&read));
}

fn listed(census: &Census) -> Vec<String> {
    let mut files = Vec::new();
    census.each_file(|file| {
        files.push(String::from_utf8(file.to_vec()).unwrap());
        Some(())
    });
    files
}

#[test]
fn a_census_lists_files_as_the_index_does() {
    // Compared with a directory's slash: `a-b/` and `a.b` come before `a/`.
    let files = [
        "README.md",
        "a-b/x",
        "a.b",
        "a.old/deep/er/x",
        "a/x",
        "a/y/z",
        "a0",
        "ab/x",
    ];
    let mut shuffled = files.to_vec();
    shuffled.extend(["a/x", "a.b"]);
    shuffled.reverse();
    let mut worktree = project(Path::new("/repo")).worktrees.remove(0);
    worktree.census = census(&shuffled);
    assert_eq!(listed(&worktree.census), files);
    assert_eq!(worktree.census.files, files.len());

    let tracks = |path: &str| worktree.tracks(&worktree.root.join(path));
    for file in files {
        assert_eq!(tracks(file), Some(Tracked::File), "{file}");
        for directory in Path::new(file).ancestors().skip(1) {
            let directory = directory.to_str().unwrap();
            assert_eq!(tracks(directory), Some(Tracked::Directory), "{directory}");
        }
    }
    for other in ["b", "a.b/x", "a/x/y", "a.old/x", "a/z", "readme.md"] {
        assert_eq!(tracks(other), None, "{other}");
    }
}

#[test]
fn a_census_of_nothing_has_only_the_root_and_none_has_not_even_that() {
    let mut worktree = project(Path::new("/repo")).worktrees.remove(0);
    let root = worktree.root.clone();
    worktree.census = census(&[]);
    assert_eq!(worktree.tracks(&root), Some(Tracked::Directory));
    assert_eq!(directories(&worktree), [root.clone()]);
    assert!(listed(&worktree.census).is_empty());
    worktree.census = Census::default();
    assert_eq!(worktree.tracks(&root), None);
    assert!(directories(&worktree).is_empty());
}

#[test]
fn a_name_in_conflict_is_a_file_and_a_directory() {
    let mut worktree = project(Path::new("/repo")).worktrees.remove(0);
    worktree.census = census(&["src", "src/main.rs"]);
    let root = worktree.root.clone();
    assert_eq!(listed(&worktree.census), ["src", "src/main.rs"]);
    assert_eq!(worktree.tracks(&root.join("src")), Some(Tracked::Directory));
    assert_eq!(
        worktree.tracks(&root.join("src/main.rs")),
        Some(Tracked::File)
    );
}

#[test]
fn an_added_file_leaves_every_other_directory_shared() {
    fn at<'a>(census: &'a Census, path: &str) -> &'a Directory {
        path.split('/').filter(|name| !name.is_empty()).fold(
            census.root.as_deref().unwrap(),
            |directory, name| {
                let mut inside = directory.directories();
                inside.find(|(known, _)| *known == name).unwrap().1
            },
        )
    }
    let files = [
        "docs/index.md",
        "src/app/view.rs",
        "src/kit/row.rs",
        "src/main.rs",
    ];
    let before = census(&files);
    let mut more = files.to_vec();
    more.push("src/app/new.rs");
    let after = census_beside([&before], &more);
    for (path, shared) in [
        ("docs", true),
        ("src/kit", true),
        ("src/app", false),
        ("src", false),
        ("", false),
    ] {
        assert_eq!(
            std::ptr::eq(at(&before, path), at(&after, path)),
            shared,
            "{path:?}"
        );
    }
    assert_ne!(before, after);

    // Without the file it is the first census again, also when nothing but
    // the files tells so.
    assert!(share(&census_beside([&after, &before], &files), &before));
    assert_eq!(census(&files), before);

    // Directories alike in all they hold are one within a census too.
    let twice = census(&["first/src/main.rs", "second/src/main.rs"]);
    assert!(std::ptr::eq(at(&twice, "first"), at(&twice, "second")));
}

#[test]
fn paths_nothing_can_open_do_not_nest_a_census_without_a_bound() {
    let longest = libc::PATH_MAX as usize;
    let deep = "a/".repeat(longest / 2 - 1) + "f";
    let deeper = "b/".repeat(200_000) + "f";
    let mut worktree = project(Path::new("/repo")).worktrees.remove(0);
    worktree.census = census(&[&deep, &deeper, "README.md"]);
    assert_eq!(listed(&worktree.census), ["README.md", &deep]);
    assert_eq!(
        worktree.tracks(&worktree.root.join(&deep)),
        Some(Tracked::File)
    );
    assert_eq!(worktree.census, census(&[&deep, "README.md"]));
}

fn git(root: &Path, arguments: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "init.defaultBranch=main",
        ])
        .args(arguments)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn symlinked_administration_recovers_a_worktree_omitted_by_git() {
    use std::{fs, os::unix::fs::symlink};

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let main = root.join("main");
    fs::create_dir(&main).unwrap();
    git(&main, &["init", "-q"]);
    git(&main, &["commit", "-qm", "init", "--allow-empty"]);
    git(&main, &["worktree", "add", "-q", "../linked"]);

    let common = main.join(".git");
    let link = common.join("worktrees/linked");
    let admin = root.join("linked-admin");
    let away = root.join("linked-admin-away");
    fs::rename(&link, &admin).unwrap();
    fs::write(admin.join("commondir"), format!("{}\n", common.display())).unwrap();
    symlink(&admin, &link).unwrap();

    let id = ProjectId::new();
    let cancellation = CancellationToken::new();
    let service = RepositoryService::system("git");
    let scan = |previous: Option<&Project>| {
        let records = service.list_worktrees(&common, &cancellation).unwrap();
        Arc::new(
            Project::read_changed_with_interest(
                id,
                common.clone(),
                &records,
                &cancellation,
                previous,
                &BTreeSet::new(),
                &|_| Interest::Metadata,
            )
            .unwrap(),
        )
    };
    let registrations =
        |plan| Registrations::within(&BTreeMap::from([(id, plan)]), DEFAULT_DIRECTORY_BUDGET);
    let initial = scan(None);
    assert_eq!(initial.worktrees.len(), 2);
    assert!(registrations(initial.clone()).failures.is_empty());

    fs::rename(&admin, &away).unwrap();
    assert!(root.join("linked/.git").is_file());
    let omitted = scan(Some(&initial));
    assert_eq!(omitted.worktrees.len(), 1);
    let watched = registrations(omitted.clone());
    assert!(watched.failures.is_empty());
    assert!(watched.desired.contains_key(&common));
    assert!(
        omitted
            .administration
            .as_ref()
            .unwrap()
            .unresolved_links
            .contains_key(&link)
    );

    // An injected watcher delivers no events. The timer alone must ask
    // the owner to list again, with metadata coverage intact.
    let (wake, events) = mpsc::sync_channel(1);
    let monitor = Monitor::with_watcher(
        move || {
            let _ = wake.try_send(());
        },
        Some(DEFAULT_DIRECTORY_BUDGET),
        |_| {
            Ok(LimitedWatcher {
                capacity: DEFAULT_DIRECTORY_BUDGET,
                ..Default::default()
            })
        },
    )
    .unwrap();
    let next_change = || {
        events.recv_timeout(Duration::from_secs(15)).unwrap();
        monitor.drain().remove(&id).unwrap()
    };
    monitor.configure(vec![omitted.clone()]);
    let registration = next_change();
    assert_eq!(registration.coverage, Some(true));
    assert!(registration.error.is_none() && registration.unwatched.is_some());

    // The timer can see the target directory before Git can list it.
    // Its completion files arrive outside the repository's watched roots.
    fs::create_dir(&admin).unwrap();
    let discovery = next_change();
    assert!(discovery.topology && discovery.membership);
    assert!(discovery.coverage.is_none() && discovery.worktrees.is_empty());
    let partial = scan(Some(&omitted));
    assert_eq!(partial.worktrees.len(), 1);
    let watched = registrations(partial.clone());
    assert!(watched.failures.is_empty());
    assert_eq!(
        watched.desired.get(&admin),
        Some(&RecursiveMode::NonRecursive)
    );
    monitor.configure(vec![partial.clone()]);
    assert_eq!(next_change().coverage, Some(true));
    // The target may already have watch coverage from another claim.
    // Catch up if Git completed the record before this plan took over.
    let registered = BTreeMap::from([(
        admin.clone(),
        RegisteredPath {
            mode: RecursiveMode::NonRecursive,
            identity: directory_identity(&admin).unwrap().unwrap(),
            acquired: false,
        },
    )]);
    let mut baseline = Change::default();
    partial.catch_up_administrative_watches(None, &registered, &mut baseline);
    assert!(!baseline.topology && !baseline.membership);
    let mut catch_up = Change::default();
    partial.catch_up_administrative_watches(Some(&omitted), &registered, &mut catch_up);
    assert!(catch_up.topology && catch_up.membership);
    let mut unchanged = Change::default();
    partial.catch_up_administrative_watches(Some(&partial), &registered, &mut unchanged);
    assert!(!unchanged.topology && !unchanged.membership);

    let projects = BTreeMap::from([(id, partial.clone())]);
    let roots = Pending::project_roots(&projects);
    let mut pending = Pending::default();
    pending.replace_projects(projects, roots);
    for entry in fs::read_dir(&away).unwrap() {
        let entry = entry.unwrap();
        fs::rename(entry.path(), admin.join(entry.file_name())).unwrap();
    }
    assert!(!pending.event(Ok(modified(admin.join("index.lock")))));
    assert!(pending.event(Ok(modified(admin.join("gitdir")))));
    assert!(pending.changes[&id].topology && pending.changes[&id].membership);
    let recovered = scan(Some(&partial));
    assert_eq!(recovered.worktrees.len(), 2);
    assert_eq!(recovered.worktrees[1].id, initial.worktrees[1].id);
    assert_eq!(recovered.worktrees[1].git_dir, admin);
    assert!(registrations(recovered.clone()).failures.is_empty());

    // Removing the registration during another outage leaves no target to recover.
    fs::rename(&admin, away.join("admin")).unwrap();
    let omitted = scan(Some(&recovered));
    let now = Instant::now();
    let mut checks = LinkChecks::default();
    checks.configure(&BTreeMap::from([(id, omitted.clone())]), now);
    assert!(checks.deadline().is_some());
    fs::remove_file(&link).unwrap();
    let removed = scan(Some(&omitted));
    let watched = registrations(removed.clone());
    assert!(watched.failures.is_empty());
    assert!(!watched.desired.contains_key(&admin));
    assert_eq!(removed.worktrees.len(), 1);
    checks.configure(&BTreeMap::from([(id, removed)]), now);
    assert!(checks.deadline().is_none());
}

#[test]
fn link_probe_registry_limits_each_project_and_all_probes() {
    let probes = LinkProbeRegistry::default();
    let project = ProjectId::new();
    let link = |number| LinkProbe {
        path: format!("/fixture/worktrees/{number}").into(),
        identity: (0, number),
    };
    let first = probes.acquire(project, link(0)).unwrap();
    assert_eq!(
        probes.acquire(project, link(1)).err(),
        Some(LinkProbeUnavailable::Deferred)
    );
    assert_eq!(
        probes.acquire(ProjectId::new(), link(0)).err(),
        Some(LinkProbeUnavailable::InFlight)
    );

    let _other_projects = (1..MAX_LINK_PROBES as u64)
        .map(|number| probes.acquire(ProjectId::new(), link(number)).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        probes
            .acquire(ProjectId::new(), link(MAX_LINK_PROBES as u64))
            .err(),
        Some(LinkProbeUnavailable::Deferred)
    );
    drop(first);
    assert!(
        probes
            .acquire(ProjectId::new(), link(MAX_LINK_PROBES as u64))
            .is_ok()
    );
}

#[test]
fn unresolved_admin_link_checks_back_off_until_the_target_is_ready() {
    let root = Path::new("/fixture");
    let mut project = project(root);
    let link = project.common_dir.join("worktrees/unresolved");
    project.administration = Some(LinkedAdministration {
        root: (0, 1),
        root_stamp: None,
        pending: BTreeMap::new(),
        unresolved_links: BTreeMap::from([(link.clone(), (0, 2))]),
    });
    let id = project.id;
    let projects = BTreeMap::from([(id, Arc::new(project))]);
    let mut now = Instant::now();
    let mut checks = LinkChecks::default();
    checks.configure(&projects, now);
    assert_eq!(checks.deadline(), Some(now + FIRST_LINK_CHECK));
    now += FIRST_LINK_CHECK;
    assert!(
        checks
            .check_due(|| now, |_, _, _| Err(LinkProbeUnavailable::InFlight))
            .is_empty()
    );
    assert_eq!(checks.deadline(), Some(now + 2 * FIRST_LINK_CHECK));

    now += 2 * FIRST_LINK_CHECK;
    assert!(
        checks
            .check_due(|| now, |_, _, _| Err(LinkProbeUnavailable::Deferred))
            .is_empty()
    );
    assert_eq!(checks.deadline(), Some(now + 2 * FIRST_LINK_CHECK));

    for (attempt, seconds) in [8, 16, 32, 60, 60].into_iter().enumerate() {
        let deadline = checks.deadline().unwrap();
        assert!(
            checks
                .check_due(|| now, |_, _, _| panic!("checked early"))
                .is_empty()
        );
        let (answer, result) = mpsc::sync_channel(1);
        let mut result = Some(result);
        assert!(
            checks
                .check_due(
                    || deadline,
                    |project, path, identity| {
                        assert_eq!(project, id);
                        assert_eq!(path, link);
                        assert_eq!(identity, (0, 2));
                        Ok(result.take().unwrap())
                    }
                )
                .is_empty()
        );
        assert!(result.is_none());
        let timeout = deadline + LINK_PROBE_TIMEOUT;
        assert_eq!(checks.deadline(), Some(timeout));
        // Leave the first probe unanswered at the sample.
        if attempt != 0 {
            answer.send(false).unwrap();
        }
        now = timeout + Duration::from_millis(2);
        assert!(
            checks
                .check_due(|| now, |_, _, _| panic!("started another probe"))
                .is_empty()
        );
        let next = now + Duration::from_secs(seconds);
        assert_eq!(checks.deadline(), Some(next));
        // Routine reconfiguration retains the backoff of the same link.
        checks.configure(&projects, now);
        assert_eq!(checks.deadline(), Some(next));
    }
    for before_deadline in [true, false] {
        let deadline = checks.deadline().unwrap();
        let (answer, result) = mpsc::sync_channel(1);
        let mut result = Some(result);
        assert!(
            checks
                .check_due(|| deadline, |_, _, _| Ok(result.take().unwrap()))
                .is_empty()
        );
        if before_deadline {
            answer.send(true).unwrap();
        }
        now = checks.deadline().unwrap() + Duration::from_millis(1);
        if !before_deadline {
            // The deadline passed while the coordinator was busy.
            answer.send(true).unwrap();
        }
        assert_eq!(
            checks.check_due(|| now, |_, _, _| panic!("started another probe")),
            BTreeSet::from([id])
        );
        assert_eq!(checks.deadline(), Some(now + MAX_LINK_CHECK_INTERVAL));
    }
    let mut replacement = (*projects[&id]).clone();
    replacement
        .administration
        .as_mut()
        .unwrap()
        .unresolved_links = BTreeMap::from([(link, (0, 3))]);
    checks.configure(&BTreeMap::from([(id, Arc::new(replacement))]), now);
    assert_eq!(checks.deadline(), Some(now + FIRST_LINK_CHECK));
}

#[test]
fn blocked_link_probe_leaves_other_projects_registerable_and_monitor_stoppable() {
    let directory = tempfile::tempdir().unwrap();
    let make_project = |name: &str| {
        let mut project = project(&directory.path().join(name));
        project.worktrees.truncate(1);
        std::fs::create_dir_all(project.common_dir.join("worktrees")).unwrap();
        project
    };
    let mut blocked = make_project("blocked");
    let link = blocked.common_dir.join("worktrees/unresolved");
    blocked.administration = Some(LinkedAdministration {
        root: (0, 1),
        root_stamp: None,
        pending: BTreeMap::new(),
        unresolved_links: BTreeMap::from([(link.clone(), (0, 2))]),
    });
    let healthy = make_project("healthy");
    let healthy_id = healthy.id;
    let blocked_id = blocked.id;
    let blocked = Arc::new(blocked);
    let (probe_started, started) = mpsc::sync_channel(1);
    let (release, wait_for_release) = mpsc::sync_channel::<()>(0);
    let wait_for_release = Mutex::new(wait_for_release);
    let (wake, events) = mpsc::sync_channel(1);
    let probes = LinkProbeRegistry::default();
    let monitor = Monitor::with_watcher_and_link_probe(
        move || {
            let _ = wake.try_send(());
        },
        Some(DEFAULT_DIRECTORY_BUDGET),
        |_| {
            Ok(LimitedWatcher {
                capacity: DEFAULT_DIRECTORY_BUDGET,
                ..Default::default()
            })
        },
        probes.clone(),
        move |_| {
            let _ = probe_started.try_send(());
            let _ = wait_for_release.lock().unwrap().recv();
            true
        },
    )
    .unwrap();
    // Release the probe before the monitor is dropped during unwinding.
    let release_on_failure = release;
    monitor.configure(vec![blocked.clone()]);
    events.recv_timeout(Duration::from_secs(5)).unwrap();
    let initial = monitor.drain();
    assert_eq!(initial[&blocked.id].coverage, Some(true));
    started.recv_timeout(Duration::from_secs(10)).unwrap();

    monitor.configure(vec![blocked, Arc::new(healthy)]);
    events.recv_timeout(Duration::from_secs(5)).unwrap();
    let registered = monitor.drain();
    assert_eq!(registered[&healthy_id].coverage, Some(true));
    let (stopped, shutdown) = mpsc::sync_channel(1);
    thread::spawn(move || {
        drop(monitor);
        let _ = stopped.send(());
    });
    shutdown.recv_timeout(Duration::from_secs(5)).unwrap();
    let probe = LinkProbe {
        path: link,
        identity: (0, 2),
    };
    assert_eq!(probes.0.lock().unwrap().get(&probe), Some(&blocked_id));
    drop(release_on_failure);
}

#[test]
fn plans_share_censuses_and_read_submodules_from_the_index() {
    let directory = tempfile::tempdir().unwrap();
    let directory = directory.path().canonicalize().unwrap();
    let first = directory.join("first");
    std::fs::create_dir_all(first.join("src")).unwrap();
    std::fs::write(first.join("src/main.rs"), "").unwrap();
    git(&first, &["init", "-q"]);
    git(&first, &["add", "."]);
    git(&first, &["commit", "-qm", "init"]);
    git(&first, &["worktree", "add", "-q", "../linked"]);
    git(&first, &["worktree", "add", "-q", "../other"]);
    let (linked, other) = (directory.join("linked"), directory.join("other"));
    std::fs::write(other.join("README.md"), "").unwrap();
    git(&other, &["add", "README.md"]);

    let service = RepositoryService::system("git");
    let cancellation = CancellationToken::default();
    let common = service.common_dir(&first, &cancellation).unwrap();
    let records = service.list_worktrees(&first, &cancellation).unwrap();
    let read = |previous: Option<&Project>, changed: &[WorktreeId]| {
        Project::read_changed(
            ProjectId::new(),
            common.clone(),
            &records,
            &cancellation,
            previous,
            &changed.iter().copied().collect(),
        )
        .unwrap()
    };
    let worktree = |plan: &Project, root: &Path| {
        plan.worktrees
            .iter()
            .find(|worktree| worktree.root == root)
            .unwrap()
            .clone()
    };
    let plan = read(None, &[]);
    let main = worktree(&plan, &first);
    assert!(
        share(&main.census, &worktree(&plan, &linked).census),
        "identical indexes share one census"
    );
    assert!(!share(&main.census, &worktree(&plan, &other).census));
    assert_eq!(
        worktree(&plan, &other).tracks(&other.join("README.md")),
        Some(Tracked::File)
    );
    assert_eq!(main.tracks(&first.join("src/main.rs")), Some(Tracked::File));
    assert_eq!(main.tracks(&first.join("src")), Some(Tracked::Directory));
    assert_eq!(main.tracks(&first), Some(Tracked::Directory));
    assert_eq!(main.tracks(&first.join("target/debug")), None);
    // Roots match by component: a sibling sharing their prefix is not
    // beneath them, and a trailing separator names the same directory.
    assert_eq!(main.tracks(&directory.join("first2/src")), None);
    assert_eq!(
        main.tracks(Path::new(&format!("{}/src/", first.display()))),
        Some(Tracked::Directory)
    );
    assert_eq!(main.tracks(&linked.join("src/main.rs")), None);
    assert!(plan.polling.is_none());

    // Re-reading a worktree whose paths did not change keeps its census.
    let again = read(Some(&plan), &[main.id]);
    assert!(share(&worktree(&again, &first).census, &main.census));

    // A gitlink is a submodule, whose contents only a periodic check sees.
    let head = git(&first, &["rev-parse", "HEAD"]);
    let gitlink = format!("160000,{},vendor/library", head.trim());
    git(&first, &["update-index", "--add", "--cacheinfo", &gitlink]);
    let submodule = read(Some(&again), &[main.id]);
    let main = worktree(&submodule, &first);
    assert_eq!(
        main.polling.as_deref(),
        Some("submodule contents require a periodic local Git check")
    );
    assert_eq!(main.tracks(&first.join("vendor")), Some(Tracked::Directory));
    // Only that worktree's files need the check; the shared metadata is
    // still watched.
    assert!(submodule.polling.is_none());
    assert!(worktree(&submodule, &linked).polling.is_none());
}

/// Runs Git, recording each command's subcommand.
#[derive(Default)]
struct Recording(Mutex<Vec<String>>);

impl Recording {
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut self.0.lock().unwrap())
    }
}

impl ProcessExecutor for Recording {
    fn execute(
        &self,
        command: &cagents::process::CommandSpec,
        cancellation: &CancellationToken,
    ) -> Result<cagents::process::ProcessOutput, cagents::process::ProcessFailure> {
        // Global options and their values precede the subcommand.
        let mut arguments = command.arguments.iter().map(|argument| argument.to_str());
        let subcommand = loop {
            match arguments.next().flatten() {
                Some("-C" | "-c") => {
                    arguments.next();
                }
                Some(option) if option.starts_with('-') => {}
                other => break other.unwrap_or_default().to_owned(),
            }
        };
        self.0.lock().unwrap().push(subcommand);
        cagents::process::SystemProcessExecutor.execute(
            &command
                .clone()
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1"),
            cancellation,
        )
    }
}

/// A repository at `first` with linked worktrees `linked` and `other`.
fn repository(directory: &Path) -> (PathBuf, Vec<WorktreeRecord>) {
    repository_with_format(directory, "sha1")
}

fn repository_with_format(directory: &Path, object_format: &str) -> (PathBuf, Vec<WorktreeRecord>) {
    let first = directory.join("first");
    std::fs::create_dir_all(first.join("src")).unwrap();
    std::fs::write(first.join("src/main.rs"), "").unwrap();
    git(
        &first,
        &["init", "-q", &format!("--object-format={object_format}")],
    );
    git(&first, &["add", "."]);
    git(&first, &["commit", "-qm", "init"]);
    git(&first, &["worktree", "add", "-q", "../linked"]);
    git(&first, &["worktree", "add", "-q", "../other"]);
    let system = RepositoryService::system("git");
    let cancellation = CancellationToken::default();
    (
        system.common_dir(&first, &cancellation).unwrap(),
        system.list_worktrees(&first, &cancellation).unwrap(),
    )
}

/// Plans every worktree of `records` as changed, on a filesystem `magic`
/// names, whatever the test's own directory is on.
fn reader<'a>(
    service: &'a RepositoryService<Recording>,
    magic: u64,
    common: &'a Path,
    records: &'a [WorktreeRecord],
) -> impl Fn(Option<&Project>) -> Result<Project, String> + 'a {
    let every = records
        .iter()
        .map(|record| record.id)
        .collect::<BTreeSet<_>>();
    let id = ProjectId::new();
    move |previous| {
        Project::read_changed_with(
            service,
            &|_| Ok(Filesystem(magic)),
            id,
            common.to_path_buf(),
            records,
            &CancellationToken::default(),
            previous,
            &every,
            &|_| Interest::default(),
        )
    }
}

#[test]
fn replans_use_git_only_for_indexes_with_a_new_census() {
    let directory = tempfile::tempdir().unwrap();
    let directory = directory.path().canonicalize().unwrap();
    let (common, records) = repository(&directory);
    let (linked, other) = (directory.join("linked"), directory.join("other"));
    let system = RepositoryService::system("git");
    let cancellation = CancellationToken::default();
    let recording = Arc::new(Recording::default());
    let service = RepositoryService::new("git", recording.clone());
    let read = reader(&service, magic::EXT4, &common, &records);

    let plan = read(None).unwrap();
    assert!(
        recording.take().is_empty(),
        "regular indexes and worktree markers are read directly without spawning Git"
    );
    for (worktree, record) in plan.worktrees.iter().zip(&records) {
        assert_eq!(worktree.root, record.path);
        assert_eq!(
            worktree.tracks(&record.path.join("src/main.rs")),
            Some(Tracked::File)
        );
        assert_eq!(
            worktree.git_dir,
            system.git_dir(&record.path, &cancellation).unwrap(),
            "the marker names the directory Git does"
        );
        assert_eq!(
            system.common_dir(&record.path, &cancellation).unwrap(),
            common
        );
    }
    for worktree in &plan.worktrees[1..] {
        assert!(
            share(&worktree.census, &plan.worktrees[0].census),
            "identical worktrees share one directory tree even on initial direct read"
        );
    }

    // A poll naming every worktree finds every index as it was read.
    let again = read(Some(&plan)).unwrap();
    assert!(recording.take().is_empty(), "no index was rewritten");
    for (worktree, old) in again.worktrees.iter().zip(&plan.worktrees) {
        assert!(share(&worktree.census, &old.census));
    }

    // Staging a content edit replaces the index and keeps its census.
    std::fs::write(other.join("src/main.rs"), "edited").unwrap();
    git(&other, &["add", "src/main.rs"]);
    let edited = read(Some(&again)).unwrap();
    assert!(recording.take().is_empty());
    for (now, before) in edited.worktrees.iter().zip(&again.worktrees) {
        assert!(share(&now.census, &before.census));
        assert_eq!(now.index != before.index, now.root == other);
    }

    // A rename keeps the entry count and builds a new census directly from the index.
    git(&other, &["mv", "src/main.rs", "src/lib.rs"]);
    let renamed = read(Some(&edited)).unwrap();
    assert!(recording.take().is_empty());
    let renamed_other = renamed
        .worktrees
        .iter()
        .find(|worktree| worktree.root == other)
        .unwrap();
    assert_eq!(renamed_other.tracks(&other.join("src/main.rs")), None);
    assert_eq!(
        renamed_other.tracks(&other.join("src/lib.rs")),
        Some(Tracked::File)
    );

    // Adding a path also reads just the one index directly.
    std::fs::write(other.join("README.md"), "").unwrap();
    git(&other, &["add", "README.md"]);
    let staged = read(Some(&renamed)).unwrap();
    assert!(recording.take().is_empty());
    let staged_other = staged
        .worktrees
        .iter()
        .find(|worktree| worktree.root == other)
        .unwrap();
    assert_eq!(
        staged_other.tracks(&other.join("README.md")),
        Some(Tracked::File)
    );

    // A path becoming a gitlink has the same name and entry count, and
    // direct parsing still detects the submodule mode so polling turns on.
    let head = records
        .iter()
        .find_map(|record| record.head_oid.as_deref())
        .unwrap();
    let gitlink = format!("160000,{head},README.md");
    git(&other, &["update-index", "--cacheinfo", &gitlink]);
    let with_gitlink = read(Some(&staged)).unwrap();
    assert!(recording.take().is_empty());
    let with_gitlink = with_gitlink
        .worktrees
        .iter()
        .find(|worktree| worktree.root == other)
        .unwrap();
    assert!(with_gitlink.census.submodules);
    assert!(with_gitlink.polling.is_some());

    // A marker Git would not follow either is left to Git to explain.
    std::fs::write(linked.join(".git"), "not a marker\n").unwrap();
    assert!(read(Some(&staged)).is_err());
    assert!(recording.take().contains(&"rev-parse".to_owned()));
}

#[test]
fn an_edit_beside_directories_of_like_names_is_told_from_the_index() {
    let directory = tempfile::tempdir().unwrap();
    let directory = directory.path().canonicalize().unwrap();
    let (common, records) = repository(&directory);
    let first = directory.join("first");
    for file in ["src-old/x", "src.old/y/z", "src.txt", "src0"] {
        std::fs::create_dir_all(first.join(file).parent().unwrap()).unwrap();
        std::fs::write(first.join(file), "").unwrap();
    }
    git(&first, &["add", "."]);
    let recording = Arc::new(Recording::default());
    let service = RepositoryService::new("git", recording.clone());
    let read = reader(&service, magic::EXT4, &common, &records);
    let before = read(None).unwrap();
    recording.take();

    std::fs::write(first.join("src.txt"), "edited").unwrap();
    git(&first, &["add", "src.txt"]);
    let after = read(Some(&before)).unwrap();
    assert!(recording.take().is_empty());
    for (now, old) in after.worktrees.iter().zip(&before.worktrees) {
        assert!(share(&now.census, &old.census));
        assert_eq!(now.index != old.index, now.root == first);
    }
}

#[test]
fn indexes_requiring_git_fall_back_to_a_census_read() {
    let directory = tempfile::tempdir().unwrap();
    let directory = directory.path().canonicalize().unwrap();
    let (common, records) = repository(&directory);
    let linked = directory.join("linked");
    let recording = Arc::new(Recording::default());
    let service = RepositoryService::new("git", recording.clone());
    let read = reader(&service, magic::EXT4, &common, &records);
    let before = read(None).unwrap();
    recording.take();
    let check_replan = |before: &Project, expected_git: &[&str]| {
        let after = read(Some(before)).unwrap();
        assert_eq!(recording.take(), expected_git);
        for (now, old) in after.worktrees.iter().zip(&before.worktrees) {
            assert!(share(&now.census, &old.census));
        }
        after
    };
    // Index v4 uses prefix compression, which the direct reader decodes without Git.
    git(&linked, &["update-index", "--index-version", "4"]);
    let compressed = check_replan(&before, &[]);

    // Split indexes carry a required lowercase extension and still fall back to Git.
    git(&linked, &["update-index", "--index-version", "2"]);
    git(
        &linked,
        &[
            "-c",
            "core.splitIndex=true",
            "update-index",
            "--split-index",
        ],
    );
    check_replan(&compressed, &["ls-files"]);
}

#[test]
fn v4_indexes_build_and_match_censuses_including_multibyte_strip_varints() {
    let directory = tempfile::tempdir().unwrap();
    let directory = directory.path().canonicalize().unwrap();
    let (common, records) = repository(&directory);
    let linked = directory.join("linked");

    // Create a path > 160 bytes followed lexicographically by a short path so
    // the index v4 strip-length varint spans multiple bytes (> 127).
    let deep = "a/".repeat(80);
    std::fs::create_dir_all(linked.join(&deep)).unwrap();
    std::fs::write(linked.join(&deep).join("deep.rs"), "deep").unwrap();
    std::fs::write(linked.join("b.rs"), "short").unwrap();
    git(&linked, &["add", "."]);
    git(&linked, &["update-index", "--index-version", "4"]);
    git(&linked, &["update-index", "--skip-worktree", "b.rs"]);

    let recording = Arc::new(Recording::default());
    let service = RepositoryService::new("git", recording.clone());
    let read = reader(&service, magic::EXT4, &common, &records);

    let initial = read(None).unwrap();
    assert!(recording.take().is_empty(), "v4 initial read avoids Git");
    let linked_wt = initial
        .worktrees
        .iter()
        .find(|worktree| worktree.root == linked)
        .unwrap();
    assert_eq!(
        linked_wt.tracks(&linked.join(&deep).join("deep.rs")),
        Some(Tracked::File)
    );
    assert_eq!(linked_wt.tracks(&linked.join("b.rs")), Some(Tracked::File));

    // Content edit on a v4 index hits the unchanged fast path.
    std::fs::write(linked.join(&deep).join("deep.rs"), "edited").unwrap();
    git(&linked, &["add", &format!("{deep}deep.rs")]);
    let edited = read(Some(&initial)).unwrap();
    assert!(recording.take().is_empty());
    for (now, old) in edited.worktrees.iter().zip(&initial.worktrees) {
        assert!(share(&now.census, &old.census));
    }

    // Adding a path to a v4 index builds the new census directly in one pass.
    std::fs::write(linked.join("c.rs"), "new").unwrap();
    git(&linked, &["add", "c.rs"]);
    let added = read(Some(&edited)).unwrap();
    assert!(recording.take().is_empty());
    let added_wt = added
        .worktrees
        .iter()
        .find(|worktree| worktree.root == linked)
        .unwrap();
    assert_eq!(added_wt.tracks(&linked.join("c.rs")), Some(Tracked::File));
    assert_eq!(
        added_wt.tracks(&linked.join(&deep).join("deep.rs")),
        Some(Tracked::File)
    );
}

#[test]
fn linked_administration_reuses_unchanged_worktrees_dir_and_invalidates_on_change() {
    let directory = tempfile::tempdir().unwrap();
    let directory = directory.path().canonicalize().unwrap();
    let (common, records) = repository(&directory);
    let recording = Arc::new(Recording::default());
    let service = RepositoryService::new("git", recording.clone());
    let read = reader(&service, magic::EXT4, &common, &records);

    let first = read(None).unwrap();
    let first_admin = first.administration.as_ref().unwrap();
    assert!(first_admin.root_stamp.is_some());
    assert!(first_admin.pending.is_empty());

    // Unchanged `.git/worktrees` reuses the cached administration entry.
    let second = read(Some(&first)).unwrap();
    assert_eq!(second.administration, first.administration);
    assert_eq!(
        second.administration.as_ref().unwrap().root_stamp,
        first_admin.root_stamp
    );

    // Creating a new unlisted directory under `.git/worktrees` changes `nlink`
    // and timestamps immediately, invalidating the cached stamp.
    let pending_dir = common.join("worktrees/pending-wt");
    std::fs::create_dir(&pending_dir).unwrap();
    let third = read(Some(&second)).unwrap();
    let third_admin = third.administration.as_ref().unwrap();
    assert!(third_admin.pending.contains_key(&pending_dir));
    assert_ne!(third_admin.root_stamp, first_admin.root_stamp);

    // Removing the pending directory clears `pending` on the next scan.
    std::fs::remove_dir(&pending_dir).unwrap();
    let fourth = read(Some(&third)).unwrap();
    assert!(fourth.administration.as_ref().unwrap().pending.is_empty());

    // A symlink inside `.git/worktrees` resolving to a known worktree disables
    // `root_stamp` caching so target disappearance is never missed.
    let known_target = fourth
        .worktrees
        .iter()
        .find(|worktree| worktree.git_dir.starts_with(common.join("worktrees")))
        .unwrap()
        .git_dir
        .clone();
    let alias_link = common.join("worktrees/alias-known");
    std::os::unix::fs::symlink(&known_target, &alias_link).unwrap();
    let with_symlink = read(Some(&fourth)).unwrap();
    let symlink_admin = with_symlink.administration.as_ref().unwrap();
    assert!(symlink_admin.pending.is_empty());
    assert!(symlink_admin.unresolved_links.is_empty());
    assert!(symlink_admin.root_stamp.is_none());
}

#[test]
fn corrupt_index_with_huge_entry_count_falls_back_without_oom() {
    let directory = tempfile::tempdir().unwrap();
    for version in [2u32, 3u32, 4u32] {
        let index_path = directory.path().join(format!("corrupt-v{version}.index"));
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"DIRC");
        bytes.extend_from_slice(&version.to_be_bytes());
        bytes.extend_from_slice(&u32::MAX.to_be_bytes());
        // Trailing 20-byte SHA-1 checksum placeholder.
        bytes.extend_from_slice(&[0u8; 20]);
        std::fs::write(&index_path, &bytes).unwrap();

        let identity = FileIdentity::of(&index_path).unwrap();
        let mut dirs = None;
        assert!(
            index::read_census(
                &index_path,
                identity,
                20,
                None,
                &mut dirs,
                Directories::default,
            )
            .is_none(),
            "v{version} corrupt huge count must return None without OOM"
        );
    }
}

#[test]
#[ignore = "measurement benchmark for #12118 git-watch direct index census parsing"]
fn measure_index_census_reads() {
    let directory = tempfile::tempdir().unwrap();
    let directory = directory.path().canonicalize().unwrap();
    let repo = directory.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init"]);
    git(&repo, &["config", "user.email", "test@example.com"]);
    git(&repo, &["config", "user.name", "Test"]);
    for dir in 0..80 {
        let sub = repo.join(format!("pkg_{dir:03}/src"));
        std::fs::create_dir_all(&sub).unwrap();
        for file in 0..50 {
            std::fs::write(sub.join(format!("mod_{file:03}.rs")), "pub fn f() {}\n").unwrap();
        }
    }
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-m", "initial 4000 files"]);
    let index_path = repo.join(".git/index");
    let system = RepositoryService::system("git");
    let cancellation = CancellationToken::default();

    for version in [2u32, 4u32] {
        git(
            &repo,
            &["update-index", "--index-version", &version.to_string()],
        );
        let size = std::fs::metadata(&index_path).unwrap().len();
        let identity = FileIdentity::of(&index_path).unwrap();

        let git_start = Instant::now();
        let mut git_paths = None;
        for _ in 0..20 {
            git_paths = Some(system.index_paths(&repo, &cancellation).unwrap());
        }
        let git_ms = git_start.elapsed().as_secs_f64() * 1000.0;
        let git_count = git_paths.as_ref().unwrap().paths.len();

        let direct_build_start = Instant::now();
        let mut built = None;
        for _ in 0..20 {
            let mut dirs = None;
            match index::read_census(
                &index_path,
                identity,
                20,
                None,
                &mut dirs,
                Directories::default,
            ) {
                Some(index::IndexCensus::Built(census)) => built = Some(census),
                _ => panic!("expected Built census for v{version}"),
            }
        }
        let direct_build_ms = direct_build_start.elapsed().as_secs_f64() * 1000.0;
        let built = built.unwrap();
        assert_eq!(built.files, git_count);

        let direct_match_start = Instant::now();
        for _ in 0..20 {
            let mut dirs = None;
            assert!(matches!(
                index::read_census(
                    &index_path,
                    identity,
                    20,
                    Some(&built),
                    &mut dirs,
                    Directories::default,
                ),
                Some(index::IndexCensus::Unchanged)
            ));
        }
        let direct_match_ms = direct_match_start.elapsed().as_secs_f64() * 1000.0;

        eprintln!(
            "v{version} ({git_count} files, {size} bytes) x20: \
             git ls-files={git_ms:.1}ms (20 spawns) | \
             direct build={direct_build_ms:.1}ms (0 spawns, {:.1}x) | \
             direct match={direct_match_ms:.1}ms (0 spawns, {:.1}x)",
            git_ms / direct_build_ms,
            git_ms / direct_match_ms,
        );
    }
}

#[test]
fn an_object_format_written_some_other_way_is_left_to_git() {
    let directory = tempfile::tempdir().unwrap();
    let common = directory.path();
    let width = |config: &str| {
        std::fs::write(common.join("config"), config).unwrap();
        index::oid_bytes(None, common)
    };
    assert_eq!(width("[core]\n\tbare = false\n"), Some(20));
    assert_eq!(width("[extensions]\n\tobjectFormat = sha256\n"), Some(32));
    assert_eq!(width("[extensions]\n\tobjectformat = sha1\n"), Some(20));
    for unusual in [
        "[extensions] objectformat = sha256\n",
        "[extensions]\n\tobjectformat = \"sha256\"\n",
        "[extensions]\n\tobjectformat = sha256 ; why\n",
        "[extensions]\n\tobjectformat = sha1\n\tobjectformat = sha256\n",
        "[extensions]\n\tobjectformat = sha256\n\tcompatobjectformat = sha1\n",
    ] {
        assert_eq!(width(unusual), None, "{unusual}");
    }
    std::fs::remove_file(common.join("config")).unwrap();
    assert_eq!(index::oid_bytes(None, common), None);
}

#[test]
fn extended_and_sha256_indexes_keep_their_census_unless_conflicted() {
    for object_format in ["sha1", "sha256"] {
        let directory = tempfile::tempdir().unwrap();
        let directory = directory.path().canonicalize().unwrap();
        let (common, records) = repository_with_format(&directory, object_format);
        let linked = directory.join("linked");
        let recording = Arc::new(Recording::default());
        let service = RepositoryService::new("git", recording.clone());
        let read = reader(&service, magic::EXT4, &common, &records);
        let initial = read(None).unwrap();
        recording.take();

        // A checkout found by its marker alone has no commit to go by.
        let unasked = records
            .iter()
            .cloned()
            .map(|record| WorktreeRecord {
                head_oid: None,
                ..record
            })
            .collect::<Vec<_>>();
        let found = reader(&service, magic::EXT4, &common, &unasked)(None).unwrap();
        assert!(recording.take().is_empty(), "{object_format}");
        for (found, initial) in found.worktrees.iter().zip(&initial.worktrees) {
            assert!(found.census == initial.census, "{object_format}");
        }

        let replan = |before: &Project, git_reads: &[&str]| {
            let after = read(Some(before)).unwrap();
            assert_eq!(recording.take(), git_reads, "{object_format}");
            for (now, old) in after.worktrees.iter().zip(&before.worktrees) {
                assert!(share(&now.census, &old.census), "{object_format}");
            }
            after
        };
        let index_path = PathBuf::from(git(&linked, &["rev-parse", "--git-path", "index"]).trim());
        let index_version = || {
            let index_path = linked.join(&index_path);
            u32::from_be_bytes(std::fs::read(index_path).unwrap()[4..8].try_into().unwrap())
        };

        std::fs::write(linked.join("src/main.rs"), "edited").unwrap();
        git(&linked, &["add", "src/main.rs"]);
        let edited = replan(&initial, &[]);

        // Skip-worktree and intent-to-add entries carry extended flags,
        // which make Git write a version 3 index.
        git(&linked, &["update-index", "--skip-worktree", "src/main.rs"]);
        assert_eq!(index_version(), 3);
        let skipped = replan(&edited, &[]);
        std::fs::write(linked.join("new.rs"), "").unwrap();
        git(&linked, &["add", "-N", "new.rs"]);
        let intended = read(Some(&skipped)).unwrap();
        assert!(recording.take().is_empty(), "{object_format}");
        assert_eq!(
            intended
                .worktrees
                .iter()
                .find(|worktree| worktree.root == linked)
                .unwrap()
                .tracks(&linked.join("new.rs")),
            Some(Tracked::File),
            "{object_format}"
        );
        // Restaging beside the intent-to-add entry parses its flag.
        std::fs::write(linked.join("src/main.rs"), "restaged").unwrap();
        let restaged = git(&linked, &["hash-object", "-w", "src/main.rs"]);
        let restaged = format!("100644,{},src/main.rs", restaged.trim());
        git(&linked, &["update-index", "--cacheinfo", &restaged]);
        assert_eq!(index_version(), 3);
        let restaged = replan(&intended, &[]);
        std::fs::write(linked.join("new.rs"), "added").unwrap();
        git(&linked, &["add", "new.rs"]);
        let added = replan(&restaged, &[]);

        // Conflict stages name the same paths, but only Git collapses them.
        let blob = git(&linked, &["hash-object", "-w", "new.rs"]);
        let blob = blob.trim();
        let removed = "0".repeat(blob.len());
        let mut update = std::process::Command::new("git")
            .arg("-C")
            .arg(&linked)
            .args(["update-index", "--index-info"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        std::io::Write::write_all(
            update.stdin.as_mut().unwrap(),
            format!("0 {removed}\tnew.rs\n100644 {blob} 2\tnew.rs\n100644 {blob} 3\tnew.rs\n")
                .as_bytes(),
        )
        .unwrap();
        assert!(update.wait().unwrap().success());
        replan(&added, &["ls-files"]);
    }
}

#[test]
fn worktrees_watched_for_metadata_alone_never_read_their_index() {
    let directory = tempfile::tempdir().unwrap();
    let directory = directory.path().canonicalize().unwrap();
    let (common, records) = repository(&directory);
    let recording = Arc::new(Recording::default());
    let service = RepositoryService::new("git", recording.clone());
    let id = ProjectId::new();
    let every = records.iter().map(|record| record.id).collect();
    let read =
        |previous: Option<&Project>, changed: &BTreeSet<WorktreeId>, active: Option<WorktreeId>| {
            Project::read_changed_with(
                &service,
                &|_| Ok(Filesystem(magic::EXT4)),
                id,
                common.clone(),
                &records,
                &CancellationToken::default(),
                previous,
                changed,
                &|worktree| {
                    if Some(worktree) == active {
                        Interest::Active
                    } else {
                        Interest::Metadata
                    }
                },
            )
            .unwrap()
        };

    let cold = read(None, &every, None);
    assert!(recording.take().is_empty(), "no index is read to plan");
    assert!(
        cold.worktrees
            .iter()
            .all(|worktree| worktree.census.root.is_none())
    );
    let projects = BTreeMap::from([(id, Arc::new(cold.clone()))]);
    let plan = Registrations::within(&projects, DEFAULT_DIRECTORY_BUDGET);
    assert!(plan.failures.is_empty() && plan.content_failures.is_empty());
    assert_eq!(
        plan.unwatched[&id], every,
        "metadata alone is still covered"
    );
    for record in &records[1..] {
        assert_eq!(plan.desired[&record.path], RecursiveMode::NonRecursive);
        assert!(plan.metadata.contains(&record.path));
    }

    // Someone starts working in one: only its index is read directly without
    // spawning Git, and the watcher asks for a read once it watches.
    let worked = records[1].id;
    let warm = read(Some(&cold), &BTreeSet::new(), Some(worked));
    assert!(recording.take().is_empty());
    let promoted = warm.worktrees.iter().find(|w| w.id == worked).unwrap();
    assert_eq!(
        promoted.tracks(&records[1].path.join("src/main.rs")),
        Some(Tracked::File)
    );
    let before = cold.worktrees.iter().find(|w| w.id == worked).unwrap();
    assert!(promoted.needs_read_after(Some(before)));
    let projects = BTreeMap::from([(id, Arc::new(warm.clone()))]);
    let plan = Registrations::within(&projects, DEFAULT_DIRECTORY_BUDGET);
    assert!(plan.desired.contains_key(&records[1].path));
    assert!(!plan.unwatched[&id].contains(&worked));

    // When the work ends its watches go, without a read: nothing it
    // missed while watched is missed by dropping the watches.
    let cooled = read(Some(&warm), &BTreeSet::new(), None);
    assert!(recording.take().is_empty());
    let demoted = cooled.worktrees.iter().find(|w| w.id == worked).unwrap();
    assert!(!demoted.needs_read_after(Some(promoted)));
    assert_eq!(cooled, cold);
}

#[test]
fn a_worktree_the_budget_reaches_only_now_is_read() {
    let directory = tempfile::tempdir().unwrap();
    let mut project = project(directory.path());
    for worktree in &mut project.worktrees {
        worktree.census = census(&["src/main.rs", "docs/index.md"]);
        for directory in directories(worktree) {
            std::fs::create_dir_all(directory).unwrap();
        }
        std::fs::create_dir_all(worktree.git_dir.join("refs")).unwrap();
    }
    std::fs::create_dir_all(project.common_dir.join("worktrees")).unwrap();
    let id = project.id;
    let (first, linked) = (project.worktrees[0].id, project.worktrees[1].id);
    let metadata = {
        let mut bare = project.clone();
        for worktree in &mut bare.worktrees {
            worktree.interest = Interest::Metadata;
        }
        Registrations::within(
            &BTreeMap::from([(id, Arc::new(bare))]),
            DEFAULT_DIRECTORY_BUDGET,
        )
        .desired
        .len()
    };
    // Room for the linked checkout's three directories, beyond the
    // first checkout's root, which its metadata already watches.
    let limit = metadata + 3;
    let plan = |active: WorktreeId| {
        let mut project = project.clone();
        for worktree in &mut project.worktrees {
            worktree.interest = if worktree.id == active {
                Interest::Active
            } else {
                Interest::Shown
            };
        }
        let projects = BTreeMap::from([(id, Arc::new(project.clone()))]);
        let unwatched = Registrations::within(&projects, limit)
            .unwatched
            .remove(&id)
            .unwrap_or_default();
        (project, unwatched)
    };
    let (worked_first, first_unwatched) = plan(first);
    assert!(first_unwatched.contains(&linked), "the budget fell short");
    // Work moves to the linked checkout: its plan is the same, it only
    // moved up the order, yet it is watched only now.
    let (worked_linked, linked_unwatched) = plan(linked);
    assert!(!linked_unwatched.contains(&linked));
    assert!(
        !worked_linked.worktrees[1].needs_read_after(Some(&worked_first.worktrees[1])),
        "the plan alone does not ask for it"
    );
    let reads = reads_after_registration(
        &worked_linked,
        Some(&worked_first),
        Some(&first_unwatched),
        &linked_unwatched,
        &BTreeSet::new(),
    );
    assert_eq!(reads.worktrees, BTreeSet::from([linked]));
    // Registering the same plan again only reads the checkouts whose
    // content watches had to be set up again.
    let again = |acquired: &BTreeSet<WorktreeId>| {
        reads_after_registration(
            &worked_linked,
            Some(&worked_linked),
            Some(&linked_unwatched),
            &linked_unwatched,
            acquired,
        )
        .worktrees
    };
    assert!(again(&BTreeSet::new()).is_empty());
    assert_eq!(again(&BTreeSet::from([first])), BTreeSet::from([first]));
}

#[test]
fn starting_untracked_coverage_owes_only_the_panel_a_catch_up_read() {
    let mut active = project(Path::new("/repo"));
    active.worktrees[0].interest = Interest::Active;
    let mut inspected = active.clone();
    inspected.worktrees[0].interest = Interest::Inspected;
    let id = inspected.worktrees[0].id;
    let reads = |next: &Project, previous: &Project| {
        reads_after_registration(
            next,
            Some(previous),
            None,
            &BTreeSet::new(),
            &BTreeSet::new(),
        )
    };

    let promoted = reads(&inspected, &active);
    assert!(promoted.untracked_only());
    assert_eq!(promoted.untracked, BTreeSet::from([id]));
    assert!(reads(&inspected, &inspected).untracked.is_empty());
    assert!(reads(&active, &inspected).untracked.is_empty());
}

#[test]
fn watch_budget_reserves_headroom_and_caps_planning_work() {
    assert_eq!(watch_budget(None), 8192);
    assert_eq!(watch_budget(Some(8192)), 2048);
    assert_eq!(watch_budget(Some(65_536)), 16_384);
    assert_eq!(watch_budget(Some(414_655)), 32_768);
}

#[test]
fn file_watches_go_to_active_then_shown_worktrees_whatever_the_project_order() {
    let directory = tempfile::tempdir().unwrap();
    let mut projects = ["a", "b"]
        .map(|name| {
            let mut project = project(&directory.path().join(name));
            for worktree in &mut project.worktrees {
                worktree.census = census(&["src/main.rs", "docs/index.md"]);
                for directory in directories(worktree) {
                    std::fs::create_dir_all(directory).unwrap();
                }
                std::fs::create_dir_all(worktree.git_dir.join("refs")).unwrap();
            }
            std::fs::create_dir_all(project.common_dir.join("worktrees")).unwrap();
            project
        })
        .to_vec();
    projects.sort_by_key(|project| project.id);
    // The later project's linked worktree is worked in, the earlier
    // project's own checkout is shown, and the rest are background.
    projects[1].worktrees[1].interest = Interest::Active;
    projects[0].worktrees[0].interest = Interest::Shown;
    let active = projects[1].worktrees[1].id;
    let shown = projects[0].worktrees[0].id;
    let projects = projects
        .into_iter()
        .map(|project| (project.id, Arc::new(project)))
        .collect::<BTreeMap<_, _>>();
    let metadata = projects
        .values()
        .flat_map(|project| project.metadata_paths().into_keys())
        .collect::<BTreeSet<_>>();
    // The roots are metadata. Two content directories per checkout
    // leave room to cover two worktrees in full.
    let registrations = Registrations::within(&projects, metadata.len() + 4);
    assert!(registrations.failures.is_empty());
    let unwatched = registrations
        .unwatched
        .values()
        .flatten()
        .copied()
        .collect::<BTreeSet<_>>();
    assert!(!unwatched.contains(&active));
    assert!(!unwatched.contains(&shown));
    assert_eq!(unwatched.len(), 2);
}

#[test]
fn indexes_on_shared_or_unknown_filesystems_are_read_on_every_replan() {
    let directory = tempfile::tempdir().unwrap();
    let directory = directory.path().canonicalize().unwrap();
    let (common, records) = repository(&directory);
    let recording = Arc::new(Recording::default());
    let service = RepositoryService::new("git", recording.clone());
    for (magic, polled) in [
        (magic::NFS, true),
        (magic::V9FS, true),
        (magic::FUSE, true),
        // Watched, as local writes reach inotify, but its attributes are
        // not known to show every rewrite.
        (0x1234_5678, false),
    ] {
        let read = reader(&service, magic, &common, &records);
        let plan = read(None).unwrap();
        assert_eq!(plan.polling.is_some(), polled, "{magic:#x}");
        assert!(
            plan.worktrees
                .iter()
                .all(|worktree| worktree.index.is_none() && worktree.polling.is_some() == polled),
            "{magic:#x}"
        );
        recording.take();
        read(Some(&plan)).unwrap();
        assert_eq!(recording.take(), ["ls-files"; 3], "{magic:#x}");
    }
}

#[test]
fn a_rewritten_index_tracking_the_same_paths_needs_no_reread() {
    struct Accepting;

    impl Watcher for Accepting {
        fn new<F: notify::EventHandler>(_: F, _: notify::Config) -> notify::Result<Self> {
            unreachable!("the test constructs it directly")
        }

        fn watch(&mut self, _: &Path, _: RecursiveMode) -> notify::Result<()> {
            Ok(())
        }

        fn unwatch(&mut self, _: &Path) -> notify::Result<()> {
            Ok(())
        }

        fn kind() -> notify::WatcherKind {
            RecommendedWatcher::kind()
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let project = project(directory.path());
    for worktree in &project.worktrees {
        std::fs::create_dir_all(worktree.root.join("src")).unwrap();
        std::fs::create_dir_all(&worktree.git_dir).unwrap();
    }
    let (wake, woken) = mpsc::channel();
    let monitor = Monitor::with_watcher(
        move || {
            let _ = wake.send(());
        },
        Some(DEFAULT_DIRECTORY_BUDGET),
        |_| Ok(Accepting),
    )
    .unwrap();
    let settle = |plan: Project| {
        monitor.configure(vec![Arc::new(plan)]);
        woken.recv_timeout(Duration::from_secs(5)).unwrap();
        monitor.drain().remove(&project.id).unwrap()
    };
    assert_eq!(
        settle(project.clone()).worktrees.len(),
        2,
        "a new plan's worktrees are read again once watched"
    );
    let mut rewritten = project.clone();
    rewritten.worktrees[0].index = Some(FileIdentity {
        device: 1,
        inode: 2,
        size: 3,
        modified: (4, 5),
        changed: (6, 7),
    });
    assert!(settle(rewritten).worktrees.is_empty());
}

fn modified(path: PathBuf) -> Event {
    Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Any))).add_path(path)
}

/// Every worktree whose files are watched reports paths the index does not
/// track, and only beside tracked ones: those are the directories watched,
/// and a deeper path is no event at all. A metadata-only worktree ignores
/// untracked paths.
#[test]
fn watched_worktrees_report_untracked_paths_beside_tracked_ones() {
    use notify::event::CreateKind;

    let mut project = project(Path::new("/repo"));
    project.worktrees[0].interest = Interest::Inspected;
    project.worktrees[1].interest = Interest::Active;
    let mut metadata_only = project.worktrees[1].clone();
    metadata_only.id = WorktreeId::new();
    metadata_only.root = PathBuf::from("/repo/metadata");
    metadata_only.git_dir = PathBuf::from("/repo/.git/worktrees/metadata");
    metadata_only.interest = Interest::Metadata;
    project.worktrees.push(metadata_only);

    let inspected = &project.worktrees[0];
    let active = &project.worktrees[1];
    let metadata = &project.worktrees[2];
    for event in [
        Event::new(EventKind::Create(CreateKind::File)).add_path(inspected.root.join("src/new.rs")),
        modified(inspected.root.join("notes.txt")),
    ] {
        let change = project.change(&event).unwrap();
        assert_eq!(change.untracked, BTreeSet::from([inspected.id]));
        assert!(change.worktrees.is_empty(), "nothing tracked changed");
        assert!(!change.membership && !change.topology && !change.references);
    }
    for event in [
        Event::new(EventKind::Create(CreateKind::File)).add_path(active.root.join("src/new.rs")),
        modified(active.root.join("src/untracked.log")),
    ] {
        let change = project.change(&event).unwrap();
        assert_eq!(change.untracked, BTreeSet::from([active.id]));
        assert!(change.worktrees.is_empty(), "nothing tracked changed");
        assert!(!change.membership && !change.topology && !change.references);
    }
    assert!(
        project
            .change(&modified(inspected.root.join("src/deep/new.rs")))
            .is_none(),
        "an untracked directory's contents are not watched"
    );
    assert!(
        project
            .change(&modified(metadata.root.join("src/untracked.log")))
            .is_none(),
        "a metadata-only worktree ignores untracked paths"
    );
    let change = project
        .change(&modified(inspected.root.join("src/main.rs")))
        .unwrap();
    assert_eq!(change.worktrees, BTreeSet::from([inspected.id]));
    assert!(change.untracked.is_empty());
}

#[test]
fn file_changes_are_local_but_shared_refs_invalidate_each_worktree() {
    let project = project(Path::new("/repo"));
    let first = &project.worktrees[0];
    let linked = &project.worktrees[1];
    let change = project
        .change(&modified(first.root.join("src/main.rs")))
        .unwrap();
    assert_eq!(change.worktrees, BTreeSet::from([first.id]));
    assert!(!change.membership);
    assert!(!change.topology);
    let untracked = project
        .change(&modified(first.root.join("src/untracked.log")))
        .unwrap();
    assert!(untracked.untracked_only());
    assert_eq!(untracked.untracked, BTreeSet::from([first.id]));
    let change = project
        .change(&modified(linked.git_dir.join("index")))
        .unwrap();
    assert_eq!(change.worktrees, BTreeSet::from([linked.id]));
    assert!(change.membership);
    assert!(!change.topology);
    let change = project
        .change(&modified(project.common_dir.join("refs/heads/main")))
        .unwrap();
    assert!(change.references);
    assert!(!change.configuration);
    assert!(
        change.worktrees.is_empty(),
        "no worktree's own files changed"
    );
    assert!(!change.topology);
    let change = project
        .change(&modified(project.common_dir.join("config")))
        .unwrap();
    assert!(change.references);
    assert!(change.configuration);
    assert_eq!(change.worktrees, BTreeSet::from([first.id, linked.id]));
    assert!(
        project
            .change(&modified(project.common_dir.join("worktrees/new/gitdir")))
            .unwrap()
            .topology
    );
    assert!(
        project
            .change(&modified(
                project.common_dir.join("worktrees/checkout.lock")
            ))
            .unwrap()
            .topology
    );
    assert!(
        project
            .change(&modified(linked.git_dir.clone()))
            .unwrap()
            .topology
    );
}

#[test]
fn a_branchs_settings_invalidate_only_the_worktree_it_is_checked_out_in() {
    let root = tempfile::tempdir().unwrap();
    let project = project(root.path());
    let common = project.common_dir.clone();
    let [first, linked] = [project.worktrees[0].id, project.worktrees[1].id];
    std::fs::create_dir_all(&project.worktrees[1].git_dir).unwrap();
    std::fs::write(common.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::write(
        project.worktrees[1].git_dir.join("HEAD"),
        "ref: refs/heads/topic\n",
    )
    .unwrap();
    let id = project.id;
    let mut pending = Pending::default();
    let projects = BTreeMap::from([(id, Arc::new(project))]);
    let roots = Pending::project_roots(&projects);
    pending.replace_projects(projects, roots);
    let config = common.join("config");
    let mut write = |text: &str| {
        std::fs::write(&config, text).unwrap();
        assert!(pending.event(Ok(modified(config.clone()))));
        pending.changes.remove(&id).unwrap()
    };

    // What the file held before the first event is not known.
    let mut text = "[core]\n\tbare = false\n".to_owned();
    let change = write(&text);
    assert!(change.configuration);
    assert_eq!(change.worktrees, BTreeSet::from([first, linked]));
    for (branch, worktrees) in [("elsewhere", vec![]), ("topic", vec![linked])] {
        text.push_str(&format!("[branch \"{branch}\"]\n\tremote = origin\n"));
        let change = write(&text);
        assert!(change.references && !change.configuration);
        assert_eq!(change.worktrees, BTreeSet::from_iter(worktrees), "{branch}");
    }
    let change = write(&text.replace("bare = false", "bare = false\n\tfileMode = false"));
    assert!(change.configuration);
    assert_eq!(change.worktrees, BTreeSet::from([first, linked]));

    // Nor is it after events were lost.
    pending.event(Err(notify::Error::generic("lost")));
    pending.changes.remove(&id);
    assert!(pending.event(Ok(modified(config.clone()))));
    assert!(pending.changes[&id].configuration);
}

#[test]
fn the_first_write_after_registration_is_told_from_shared_settings() {
    let directory = tempfile::tempdir().unwrap();
    let project = project(directory.path());
    let [first, linked] = [&project.worktrees[0], &project.worktrees[1]];
    for (worktree, branch) in [(first, "main"), (linked, "topic")] {
        std::fs::create_dir_all(&worktree.root).unwrap();
        std::fs::create_dir_all(&worktree.git_dir).unwrap();
        std::fs::write(
            worktree.git_dir.join("HEAD"),
            format!("ref: refs/heads/{branch}\n"),
        )
        .unwrap();
    }
    let config = project.common_dir.join("config");
    let text = "[core]\n\tbare = false\n";
    std::fs::write(&config, text).unwrap();
    // Git replaces the file by renaming its lock into place.
    let write = |text: &str| {
        let lock = config.with_extension("lock");
        std::fs::write(&lock, text).unwrap();
        std::fs::rename(&lock, &config).unwrap();
    };
    let start = || {
        let (wake, woken) = mpsc::sync_channel(1);
        let monitor = Monitor::start(move || {
            let _ = wake.try_send(());
        })
        .unwrap();
        monitor.configure(vec![Arc::new(project.clone())]);
        let monitor = (monitor, woken);
        wait_for(&monitor, project.id, "initial configuration", |change| {
            change.coverage == Some(true) && change.rescan && change.configuration
        });
        // macOS can report the checkouts' creation only now.
        while monitor.1.recv_timeout(Duration::from_millis(200)).is_ok() {
            monitor.0.drain();
        }
        monitor
    };

    let monitor = start();
    write(&format!(
        "{text}[branch \"topic\"]\n\tcagents-base = main\n"
    ));
    wait_for(&monitor, project.id, "a branch's own setting", |change| {
        assert!(!change.configuration, "{change:?}");
        // Reported later still, their creation comes with the write and names
        // both. The write alone is no change of topology.
        assert!(
            change.topology || !change.worktrees.contains(&first.id),
            "{change:?}"
        );
        change.references && change.worktrees.contains(&linked.id)
    });
    drop(monitor);

    let monitor = start();
    write("[core]\n\tbare = false\n\tfileMode = false\n");
    wait_for(&monitor, project.id, "a shared setting", |change| {
        change.configuration && change.worktrees == BTreeSet::from([first.id, linked.id])
    });
}

#[test]
fn events_from_external_linked_administration_reach_its_worktree() {
    let mut project = project(Path::new("/repo"));
    let linked = &mut project.worktrees[1];
    linked.git_dir = PathBuf::from("/external/linked-admin");
    linked.interest = Interest::Metadata;
    linked.census = Census::default();
    let linked_id = linked.id;
    let event = modified(linked.git_dir.join("locked"));
    let id = project.id;
    let mut pending = Pending::default();
    let projects = BTreeMap::from([(id, Arc::new(project))]);
    let roots = Pending::project_roots(&projects);
    pending.replace_projects(projects, roots);

    assert!(pending.event(Ok(event)));
    let change = &pending.changes[&id];
    assert_eq!(change.worktrees, BTreeSet::from([linked_id]));
    assert!(change.topology && change.membership);
}

#[test]
fn bursts_coalesce_and_closing_a_project_removes_its_routing() {
    let project = project(Path::new("/repo"));
    let mut pending = Pending::default();
    let projects = BTreeMap::from([(project.id, Arc::new(project.clone()))]);
    let roots = Pending::project_roots(&projects);
    pending.replace_projects(projects, roots);
    for _ in 0..10_000 {
        pending.event(Ok(modified(project.worktrees[0].root.join("src/main.rs"))));
    }
    assert_eq!(pending.changes.len(), 1);
    assert_eq!(pending.changes[&project.id].worktrees.len(), 1);
    pending.replace_projects(BTreeMap::new(), OwnersByPath::new());
    pending.event(Ok(modified(project.worktrees[0].root.join("src/main.rs"))));
    assert!(pending.changes.is_empty());
}

#[test]
fn a_spent_budget_still_watches_every_projects_worktree_list() {
    let directory = tempfile::tempdir().unwrap();
    let projects = [("large", 64), ("small", 0)]
        .map(|(name, modules)| {
            let mut project = project(&directory.path().join(name));
            let files = (0..modules)
                .map(|module| format!("src/{module}/mod.rs"))
                .chain(["src/main.rs".to_owned()])
                .collect::<Vec<_>>();
            let shared = census(&files.iter().map(String::as_str).collect::<Vec<_>>());
            for worktree in &mut project.worktrees {
                worktree.census = shared.clone();
                for directory in directories(worktree) {
                    std::fs::create_dir_all(directory).unwrap();
                }
                std::fs::create_dir_all(worktree.git_dir.join("refs")).unwrap();
            }
            std::fs::create_dir_all(project.common_dir.join("worktrees")).unwrap();
            (project.id, Arc::new(project))
        })
        .into_iter()
        .collect::<BTreeMap<_, _>>();
    let metadata = projects
        .values()
        .flat_map(|project| project.metadata_paths().into_keys())
        .collect::<BTreeSet<_>>();
    // Room for all metadata and a single content directory.
    let registrations = Registrations::within(&projects, metadata.len() + 1);
    for project in projects.values() {
        assert_eq!(
            registrations
                .desired
                .get(&project.common_dir.join("worktrees")),
            Some(&RecursiveMode::NonRecursive)
        );
        for worktree in &project.worktrees {
            assert!(
                registrations
                    .desired
                    .contains_key(worktree.root.parent().unwrap())
            );
            assert!(registrations.desired.contains_key(&worktree.git_dir));
        }
        assert!(
            !registrations.failures.contains_key(&project.id),
            "every project's metadata is still watched"
        );
        assert_eq!(
            registrations
                .content_failures
                .get(&project.id)
                .map(String::as_str),
            Some("directory watch limit reached"),
            "content left unwatched is still reported, so it is polled"
        );
    }
    // One directory covers at most the small project's own checkout,
    // whose root is already watched as the repository's parent.
    let unwatched = |worktree: &Worktree| {
        registrations
            .unwatched
            .values()
            .any(|unwatched| unwatched.contains(&worktree.id))
    };
    for project in projects.values() {
        let large = directories(&project.worktrees[0]).len() > 2;
        for (index, worktree) in project.worktrees.iter().enumerate() {
            if large || index > 0 {
                assert!(unwatched(worktree), "{:?}", worktree.root);
            }
        }
    }
    assert_eq!(registrations.desired.len(), metadata.len() + 1);
    let complete = Registrations::within(&projects, DEFAULT_DIRECTORY_BUDGET);
    assert!(complete.failures.is_empty());
    assert!(complete.content_failures.is_empty());
    assert!(complete.unwatched.is_empty());
}

#[test]
fn metadata_bursts_ignore_locks_but_keep_real_rename_destinations() {
    use notify::event::{AccessKind, RenameMode};

    let project = project(Path::new("/repo"));
    let linked = &project.worktrees[1];
    let mut pending = Pending::default();
    pending
        .projects
        .insert(project.id, Arc::new(project.clone()));
    pending
        .roots
        .insert(project.common_dir.clone(), BTreeSet::from([project.id]));
    assert!(pending.event(Ok(modified(linked.git_dir.join("HEAD")))));
    assert_eq!(
        pending.changes[&project.id].worktrees,
        BTreeSet::from([linked.id])
    );
    assert!(!pending.changes[&project.id].membership);
    for _ in 0..10_000 {
        for path in ["index.lock", "logs/HEAD", "objects/pack/tmp_pack"] {
            assert!(!pending.event(Ok(modified(linked.git_dir.join(path)))));
        }
        assert!(!pending.event(Ok(
            Event::new(EventKind::Access(AccessKind::Any)).add_path(linked.git_dir.join("index"))
        )));
    }
    assert!(
        !pending.changes[&project.id].membership,
        "old queued work must not make noise signal new work"
    );
    let renamed = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
        .add_path(linked.git_dir.join("index.lock"))
        .add_path(linked.git_dir.join("index"));
    assert!(pending.event(Ok(renamed)));
    assert!(pending.changes[&project.id].membership);
    assert_eq!(
        pending.changes[&project.id].worktrees,
        BTreeSet::from([linked.id])
    );

    let refs = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
        .add_path(project.common_dir.join("refs/heads/main.lock"))
        .add_path(project.common_dir.join("refs/heads/main"));
    let change = project.change(&refs).unwrap();
    assert!(change.references);
    assert!(!change.membership);
    assert!(change.worktrees.is_empty());
}

#[test]
fn a_checkout_inside_a_bare_repository_keeps_its_own_lock_files() {
    let mut project = project(Path::new("/repo"));
    let common = project.common_dir.clone();
    project.worktrees.remove(0);
    let main = &mut project.worktrees[0];
    main.root = common.join("main");
    main.git_dir = common.join("worktrees/main");
    main.census = census(&["Cargo.lock", "logs/today.txt"]);
    let (id, root) = (main.id, main.root.clone());
    for path in ["Cargo.lock", "logs/today.txt"] {
        let change = project.change(&modified(root.join(path))).unwrap();
        assert_eq!(change.worktrees, BTreeSet::from([id]), "{path}");
        assert!(!change.membership && !change.topology, "{path}");
    }
    for path in [
        "index.lock",
        "logs/HEAD",
        "worktrees/main/index.lock",
        "worktrees/main/logs/HEAD",
    ] {
        assert!(
            project.change(&modified(common.join(path))).is_none(),
            "{path}"
        );
    }
}

#[test]
fn metadata_status_and_topology_keep_their_original_worktree_scope() {
    use notify::event::{CreateKind, RemoveKind};

    let project = project(Path::new("/repo"));
    let linked = &project.worktrees[1];
    for path in ["HEAD", "MERGE_HEAD", "config.worktree", "rebase-merge/done"] {
        let change = project
            .change(&modified(linked.git_dir.join(path)))
            .unwrap();
        assert_eq!(change.worktrees, BTreeSet::from([linked.id]), "{path}");
        assert!(!change.membership, "{path}");
        assert!(!change.topology, "{path}");
    }
    for path in ["gitdir", "commondir", "locked"] {
        let change = project
            .change(&modified(linked.git_dir.join(path)))
            .unwrap();
        assert_eq!(change.worktrees, BTreeSet::from([linked.id]));
        assert!(change.membership && change.topology, "{path}");
    }
    for path in ["config", "packed-refs", "refs/heads/main"] {
        let change = project
            .change(&modified(project.common_dir.join(path)))
            .unwrap();
        assert!(change.references, "{path}");
        assert!(!change.membership, "{path}");
    }
    let source = linked.root.join("src");
    assert!(
        !project
            .change(&modified(source.clone()))
            .unwrap()
            .membership
    );
    for (kind, appeared) in [
        (EventKind::Create(CreateKind::Folder), true),
        (EventKind::Remove(RemoveKind::Folder), false),
    ] {
        let change = project
            .change(&Event::new(kind).add_path(source.clone()))
            .unwrap();
        assert!(change.membership);
        assert_eq!(change.directories, appeared, "{kind:?}");
        assert_eq!(change.worktrees, BTreeSet::from([linked.id]));
    }
    // An index write moves the census, not what stands on disk.
    let staged = project
        .change(&modified(linked.git_dir.join("index")))
        .unwrap();
    assert!(staged.membership && !staged.directories);
    assert!(
        project
            .change(&modified(linked.root.join(".git")))
            .unwrap()
            .topology
    );
    assert!(
        project
            .change(&modified(project.common_dir.join("worktrees/new/gitdir")))
            .unwrap()
            .topology
    );
}

#[test]
fn a_checkout_removed_without_git_or_a_reftable_write_is_seen() {
    let mut project = project(Path::new("/repo"));
    // Only Git's bookkeeping is watched in it, so nothing of its census
    // claims the event from its parent directory.
    project.worktrees[1].interest = Interest::Metadata;
    project.worktrees[1].census = Census::default();
    let linked = &project.worktrees[1];
    for kind in [
        EventKind::Remove(notify::event::RemoveKind::Folder),
        EventKind::Modify(ModifyKind::Name(notify::event::RenameMode::From)),
    ] {
        let change = project
            .change(&Event::new(kind).add_path(linked.root.clone()))
            .unwrap();
        assert!(change.topology && change.membership, "{kind:?}");
        assert!(change.worktrees.contains(&linked.id));
    }
    assert!(
        project
            .change(
                &Event::new(EventKind::Modify(ModifyKind::Metadata(
                    notify::event::MetadataKind::Any
                )))
                .add_path(linked.root.clone())
            )
            .is_none(),
        "touching the directory moves nothing"
    );
    assert!(
        project
            .change(&modified(project.common_dir.join("reftable/tables.list")))
            .unwrap()
            .references
    );
}

#[test]
fn oversized_sparse_censuses_bound_filesystem_work_and_owner_storage() {
    let directory = tempfile::tempdir().unwrap();
    let mut project = project(directory.path());
    project.worktrees.truncate(1);
    let files = (0..DEFAULT_DIRECTORY_BUDGET * 4)
        .map(|index| format!("module{index:06}/file.rs"))
        .collect::<Vec<_>>();
    project.worktrees[0].census = census(&files.iter().map(String::as_str).collect::<Vec<_>>());
    let root = project.worktrees[0].root.clone();
    std::fs::create_dir_all(root.join(".git/refs")).unwrap();
    std::fs::create_dir_all(root.join(".git/worktrees")).unwrap();
    let id = project.id;
    let projects = BTreeMap::from([(id, Arc::new(project))]);
    let mut inspected = BTreeSet::new();
    let mut checks = 0;
    let registrations = Registrations::within_with(&projects, DEFAULT_DIRECTORY_BUDGET, |path| {
        checks += 1;
        inspected.insert(path.to_owned());
        std::fs::symlink_metadata(path)
    });
    assert!(
        checks <= DEFAULT_DIRECTORY_BUDGET,
        "the budget bounds actual metadata calls, not only successful watches"
    );
    assert!(!inspected.contains(&root.join("module032767")));
    assert!(registrations.desired.len() <= DEFAULT_DIRECTORY_BUDGET);
    assert_eq!(
        registrations.owners.len(),
        registrations.desired.len(),
        "rejected paths must not grow the owner map"
    );
    assert_eq!(
        registrations.content_failures[&id],
        "directory watch limit reached"
    );
    assert_eq!(
        registrations.desired[&root.join(".git/worktrees")],
        RecursiveMode::NonRecursive
    );
}

#[test]
fn what_a_missing_directory_would_hold_takes_nothing_from_the_budget() {
    let directory = tempfile::tempdir().unwrap();
    let mut project = project(directory.path());
    project.worktrees.truncate(1);
    // As in a sparse checkout, whose index lists what it leaves out.
    let files = (0..100)
        .map(|index| format!("absent/module{index}/file.rs"))
        .chain(["src/main.rs".to_owned()])
        .collect::<Vec<_>>();
    project.worktrees[0].census = census(&files.iter().map(String::as_str).collect::<Vec<_>>());
    let root = project.worktrees[0].root.clone();
    for path in [".git/refs", ".git/worktrees", "src"] {
        std::fs::create_dir_all(root.join(path)).unwrap();
    }
    let metadata = project.metadata_paths().len();
    let projects = BTreeMap::from([(project.id, Arc::new(project))]);
    // One look at the missing directory and a watch on the other.
    let registrations = Registrations::within(&projects, metadata + 2);
    assert!(registrations.desired.contains_key(&root.join("src")));
    assert!(registrations.content_failures.is_empty());
    assert!(registrations.unwatched.is_empty());
}

#[test]
fn shared_registered_paths_keep_all_owners_when_content_work_is_exhausted() {
    let directory = tempfile::tempdir().unwrap();
    let mut first = project(directory.path());
    first.worktrees.truncate(1);
    first.worktrees[0].census = census(&["src/a/file.rs", "src/b/file.rs"]);
    let worktree = &first.worktrees[0];
    for path in [".git/refs", ".git/worktrees", "src/a", "src/b"] {
        std::fs::create_dir_all(worktree.root.join(path)).unwrap();
    }
    let mut second = first.clone();
    second.id = ProjectId::new();
    let ids = BTreeSet::from([first.id, second.id]);
    let metadata = first.metadata_paths().len();
    let projects = BTreeMap::from([(first.id, Arc::new(first)), (second.id, Arc::new(second))]);
    let registrations = Registrations::within(&projects, metadata + 2);
    assert_eq!(registrations.content_failures.len(), 2);
    for (path, owners) in &registrations.owners {
        assert_eq!(
            owners, &ids,
            "shared native watch failures/rearms must reach both owners: {path:?}"
        );
    }
    assert_eq!(registrations.desired.len(), metadata + 2);
}

/// `count` checkouts inside another one, beside it and beside each other by
/// name, all tracking `files`, whose directories exist.
fn nested_checkouts(directory: &Path, count: usize, files: &[&str]) -> Project {
    let mut project = project(directory);
    let [first, linked] = [0, 1].map(|index| project.worktrees[index].clone());
    let census = census(files);
    let roots = [
        first.root.clone(),
        directory.join("first-2"),
        directory.join("first.old"),
    ]
    .into_iter()
    .chain((0..count).map(|index| first.root.join(format!(".worktrees/topic-{index}"))));
    project.worktrees = roots
        .enumerate()
        .map(|(index, root)| Worktree {
            id: WorktreeId::new(),
            git_dir: if index == 0 {
                first.git_dir.clone()
            } else {
                project.common_dir.join(format!("worktrees/{index}"))
            },
            root,
            census: census.clone(),
            interest: Interest::Shown,
            ..linked.clone()
        })
        .collect();
    std::fs::create_dir_all(project.common_dir.join("refs/heads")).unwrap();
    for worktree in &project.worktrees {
        std::fs::create_dir_all(&worktree.git_dir).unwrap();
        for directory in directories(worktree) {
            std::fs::create_dir_all(directory).unwrap();
        }
    }
    project
}

#[test]
fn every_owner_and_outermost_recursive_root_is_found_among_nested_checkouts() {
    let directory = tempfile::tempdir().unwrap();
    let files = [
        "src/main.rs",
        "src/app/view.rs",
        ".worktrees/topic-0/src/x.rs",
    ];
    let checkouts = nested_checkouts(directory.path(), 2, &files);
    let only = |index: usize, interest| {
        Arc::new(Project {
            id: ProjectId::new(),
            worktrees: vec![Worktree {
                interest,
                ..checkouts.worktrees[index].clone()
            }],
            ..checkouts.clone()
        })
    };
    // The outer checkout tracks files where the inner one is. The inner one
    // is watched first, so with little budget the outer one never claims the
    // directories they share, and must still be told of changes there.
    let outer = only(0, Interest::Shown);
    let inner = only(3, Interest::Active);
    let beside = only(1, Interest::Shown);
    let shared = inner.worktrees[0].root.join("src");
    let projects =
        BTreeMap::from([&outer, &inner, &beside].map(|project| (project.id, project.clone())));
    let mut claimed_by_inner_alone = false;
    for limit in 0..64 {
        let registrations = Registrations::within(&projects, limit);
        for path in registrations.desired.keys() {
            for project in projects.values() {
                if project.worktrees[0].tracks(path) == Some(Tracked::Directory) {
                    assert!(
                        registrations.owners[path].contains(&project.id),
                        "{path:?} with {limit}"
                    );
                }
            }
        }
        claimed_by_inner_alone |= registrations.desired.contains_key(&shared)
            && registrations
                .unwatched
                .get(&outer.id)
                .is_some_and(|unwatched| unwatched.contains(&outer.worktrees[0].id));
    }
    assert!(claimed_by_inner_alone);

    let mut registrations = Registrations::within(&projects, DEFAULT_DIRECTORY_BUDGET);
    // `src-2` sorts after everything beneath `src`, and isn't beneath it.
    let first = &outer.worktrees[0].root;
    for path in ["src", "src/app"] {
        registrations
            .desired
            .insert(first.join(path), RecursiveMode::Recursive);
    }
    registrations
        .desired
        .insert(first.join("src-2"), RecursiveMode::NonRecursive);
    let desired = registrations.desired.clone();
    let expected = desired
        .keys()
        .filter_map(|path| {
            let root = path
                .ancestors()
                .skip(1)
                .filter(|root| desired.get(*root) == Some(&RecursiveMode::Recursive))
                .last()?;
            Some((path.clone(), root.to_owned()))
        })
        .collect::<BTreeMap<_, _>>();
    assert!(expected.contains_key(&first.join("src/app")));
    assert_eq!(registrations.combine_overlapping_watches(), expected);
}

/// What one more registration costs with the whole directory budget in use,
/// as on a machine with hundreds of checkouts.
#[test]
#[ignore = "a measurement"]
fn measure_registration_with_hundreds_of_checkouts() {
    // Tens of thousands of directories don't belong in a RAM-backed `/tmp`.
    let directory = tempfile::tempdir_in("/var/tmp").unwrap();
    let files = (0..100)
        .map(|index| format!("crates/part-{}/src/area/module-{index}/mod.rs", index % 10))
        .collect::<Vec<_>>();
    let files = files.iter().map(String::as_str).collect::<Vec<_>>();
    let project = Arc::new(nested_checkouts(directory.path(), 300, &files));
    let projects = BTreeMap::from([(project.id, project.clone())]);
    let mut watcher = LimitedWatcher {
        capacity: usize::MAX,
        ..LimitedWatcher::default()
    };
    let mut registered = BTreeMap::new();
    for pass in ["first", "second", "third"] {
        let started = Instant::now();
        let mut lap = started;
        let mut step = |name: &str| {
            println!("{pass} {name}: {:?}", lap.elapsed());
            lap = Instant::now();
        };
        let mut plan = Registrations::within(&projects, MAX_DIRECTORY_BUDGET);
        step("plan");
        let covered = plan.combine_overlapping_watches();
        step("combine");
        let watches = WatchOwners::new(&plan.desired, Arc::new(plan.owners.clone()), covered);
        step("owners");
        reconcile(
            &mut watcher,
            &mut registered,
            &mut BTreeMap::new(),
            &plan.desired,
            &plan.metadata,
            &watches.paths,
            &Rearm::default(),
            &mut plan.failures,
        );
        step("reconcile");
        let empty = BTreeSet::new();
        let planned_unwatched = plan.unwatched.get(&project.id).unwrap_or(&empty);
        project.watched_files(&registered, planned_unwatched, false);
        project.watched_files(&registered, planned_unwatched, true);
        step("watched files");
        println!(
            "{pass}: {} watches, {:?}",
            registered.len(),
            started.elapsed()
        );
    }
}

#[test]
fn symlink_and_missing_ancestors_are_not_followed_and_can_be_recreated() {
    let directory = tempfile::tempdir().unwrap();
    let mut project = project(directory.path());
    project.worktrees.truncate(1);
    project.worktrees[0].census = census(&[
        "a/nested/file.rs",
        "a-other/file.rs",
        "missing/nested/file.rs",
        "missing-other/file.rs",
    ]);
    let root = project.worktrees[0].root.clone();
    std::fs::create_dir_all(root.join(".git/refs")).unwrap();
    std::fs::create_dir_all(root.join(".git/worktrees")).unwrap();
    std::fs::create_dir_all(root.join("a-other")).unwrap();
    std::fs::create_dir_all(root.join("missing-other")).unwrap();
    let outside = directory.path().join("outside");
    std::fs::create_dir_all(outside.join("nested")).unwrap();
    std::os::unix::fs::symlink(&outside, root.join("a")).unwrap();
    let id = project.id;
    let projects = BTreeMap::from([(id, Arc::new(project))]);
    let registrations = Registrations::within(&projects, DEFAULT_DIRECTORY_BUDGET);
    assert!(registrations.desired.contains_key(&root));
    assert!(registrations.desired.contains_key(&root.join("a-other")));
    for path in ["a", "a/nested", "missing", "missing/nested"] {
        assert!(
            !registrations.desired.contains_key(&root.join(path)),
            "{path}"
        );
    }
    std::fs::remove_file(root.join("a")).unwrap();
    std::fs::create_dir_all(root.join("a/nested")).unwrap();
    std::fs::create_dir_all(root.join("missing/nested")).unwrap();
    let registrations = Registrations::within(&projects, DEFAULT_DIRECTORY_BUDGET);
    for path in ["a", "a/nested", "missing", "missing/nested"] {
        assert!(
            registrations.desired.contains_key(&root.join(path)),
            "{path}"
        );
    }
    assert!(registrations.failures.is_empty());
}

fn wait_for(
    (monitor, woken): &(Monitor, mpsc::Receiver<()>),
    project: ProjectId,
    phase: &str,
    predicate: impl Fn(&Change) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut last_change = None;
    loop {
        if woken.try_recv().is_ok()
            && let Some(change) = monitor.drain().remove(&project)
        {
            if predicate(&change) {
                return;
            }
            last_change = Some(change);
        }
        assert!(
            Instant::now() < deadline,
            "watch event did not arrive during {phase}; last change: {last_change:?}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn native_watcher_observes_atomic_replacement_and_recreated_directory() {
    let directory = tempfile::tempdir().unwrap();
    let mut project = project(directory.path());
    project.worktrees.truncate(1);
    let worktree = &project.worktrees[0];
    let source = worktree.root.join("src");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::create_dir_all(&worktree.git_dir).unwrap();
    let file = source.join("main.rs");
    std::fs::write(&file, "first").unwrap();
    let (wake, woken) = mpsc::sync_channel(1);
    let monitor = (
        Monitor::start(move || {
            let _ = wake.try_send(());
        })
        .unwrap(),
        woken,
    );
    monitor.0.configure(vec![Arc::new(project.clone())]);
    wait_for(&monitor, project.id, "initial configuration", |change| {
        change.coverage == Some(true) && change.error.is_none()
    });
    let replacement = source.join(".save");
    std::fs::write(&replacement, "second").unwrap();
    std::fs::rename(&replacement, &file).unwrap();
    wait_for(&monitor, project.id, "atomic replacement", |change| {
        change.worktrees.contains(&worktree.id)
    });
    // Retain the old inode so the filesystem cannot immediately reuse its
    // identity for the replacement this test expects us to re-register.
    let original_directory = std::fs::File::open(&source).unwrap();
    let original_identity = original_directory.metadata().unwrap();
    std::fs::remove_dir_all(&source).unwrap();
    std::fs::create_dir(&source).unwrap();
    let replacement_identity = std::fs::metadata(&source).unwrap();
    assert_ne!(
        (original_identity.dev(), original_identity.ino()),
        (replacement_identity.dev(), replacement_identity.ino())
    );
    std::fs::write(&file, "third").unwrap();
    wait_for(&monitor, project.id, "directory recreation", |change| {
        change.membership
    });
    // The path set is unchanged, but the directory inode changed. Rearm
    // it instead of trusting a stale native registration for that path.
    // On macOS FSEvents, a coalesced Remove event for the replaced directory
    // can arrive right after the first configure and retire the watch again;
    // re-configure once more as the host does whenever coverage drops to false.
    monitor.0.configure(vec![Arc::new(project.clone())]);
    // Configure completion must be acknowledged even when paths compare
    // equal, so edits cannot race the re-registration barrier.
    {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut last_change = None;
        loop {
            if monitor.1.try_recv().is_ok()
                && let Some(change) = monitor.0.drain().remove(&project.id)
            {
                if change.coverage == Some(true) && change.error.is_none() {
                    break;
                }
                if change.coverage == Some(false) && change.recoverable {
                    monitor.0.configure(vec![Arc::new(project.clone())]);
                }
                last_change = Some(change);
            }
            assert!(
                Instant::now() < deadline,
                "watch event did not arrive during rearm acknowledgement; last change: {last_change:?}"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
    std::fs::write(&file, "fourth").unwrap();
    wait_for(&monitor, project.id, "post-rearm tracked edit", |change| {
        change.worktrees.contains(&worktree.id)
    });
    drop(original_directory);
}

#[test]
fn native_watcher_observes_marker_changes_in_metadata_only_checkouts() {
    let directory = tempfile::tempdir().unwrap();
    let mut project = project(directory.path());
    let linked = &mut project.worktrees[1];
    linked.interest = Interest::Metadata;
    linked.census = Census::default();
    for path in [&project.common_dir, &linked.git_dir, &linked.root] {
        std::fs::create_dir_all(path).unwrap();
    }
    let marker = linked.root.join(".git");
    let aside = linked.root.join("marker-aside");
    std::fs::write(&marker, "gitdir: fixture").unwrap();
    let (wake, woken) = mpsc::sync_channel(1);
    let monitor = (
        Monitor::start(move || {
            let _ = wake.try_send(());
        })
        .unwrap(),
        woken,
    );
    let id = project.id;
    monitor.0.configure(vec![Arc::new(project)]);
    wait_for(&monitor, id, "registration", |change| {
        change.coverage == Some(true)
    });
    std::fs::rename(&marker, &aside).unwrap();
    wait_for(&monitor, id, "marker moved away", |change| {
        change.topology && change.membership
    });
    std::fs::rename(&aside, &marker).unwrap();
    wait_for(&monitor, id, "marker returned", |change| {
        change.topology && change.membership
    });
}

/// An injected backend for the real registration transition. By default
/// each requested root consumes one slot; walk_recursive also counts the
/// descendant directory marks needed by recursive batch recovery.
#[derive(Default)]
struct LimitedWatcher {
    capacity: usize,
    walk_recursive: bool,
    active: BTreeMap<PathBuf, RecursiveMode>,
    attempts: Vec<PathBuf>,
    removals: Vec<PathBuf>,
    fail: BTreeSet<PathBuf>,
    remove_after_watch: Option<PathBuf>,
    replace_after_watch: Option<PathBuf>,
    /// The coordinator's memory of metadata eviction could not admit.
    unadmitted: BTreeMap<PathBuf, Instant>,
}

impl Watcher for LimitedWatcher {
    fn new<F: notify::EventHandler>(_: F, _: notify::Config) -> notify::Result<Self> {
        Ok(Self::default())
    }

    fn watch(&mut self, path: &Path, mode: RecursiveMode) -> notify::Result<()> {
        self.attempts.push(path.to_owned());
        if self.fail.contains(path) {
            // Like a failed recursive walk, the root can already be
            // installed when a later descendant exceeds the quota.
            self.active.insert(path.to_owned(), mode);
            return Err(
                notify::Error::new(notify::ErrorKind::MaxFilesWatch).add_path(path.join("new"))
            );
        }
        if !self.active.contains_key(path) && self.active.len() >= self.capacity {
            return Err(
                notify::Error::new(notify::ErrorKind::MaxFilesWatch).add_path(path.to_owned())
            );
        }
        self.active.insert(path.to_owned(), mode);
        if self.walk_recursive && mode == RecursiveMode::Recursive {
            for child in std::fs::read_dir(path).map_err(notify::Error::io)? {
                let child = child.map_err(notify::Error::io)?;
                if child.file_type().map_err(notify::Error::io)?.is_dir() {
                    self.watch(&child.path(), mode)?;
                }
            }
        }
        if self.remove_after_watch.as_deref() == Some(path) {
            std::fs::remove_dir(path).unwrap();
        }
        if self.replace_after_watch.as_deref() == Some(path) {
            self.replace_after_watch.take();
            std::fs::rename(path, path.with_extension("old")).unwrap();
            std::fs::create_dir(path).unwrap();
        }
        Ok(())
    }

    fn unwatch(&mut self, path: &Path) -> notify::Result<()> {
        self.removals.push(path.to_owned());
        let Some(mode) = self.active.remove(path) else {
            return Err(notify::Error::watch_not_found().add_path(path.to_owned()));
        };
        if mode == RecursiveMode::Recursive {
            self.active.retain(|child, _| !child.starts_with(path));
        }
        Ok(())
    }

    fn kind() -> notify::WatcherKind {
        notify::WatcherKind::NullWatcher
    }
}

impl LimitedWatcher {
    // Like notify's inotify event batch, stop adding descendant watches
    // after the first quota error, without reporting skipped directories.
    fn expand_batch(&mut self, directories: &[PathBuf]) -> notify::Result<()> {
        for directory in directories {
            self.watch(directory, RecursiveMode::Recursive)?;
        }
        Ok(())
    }

    fn file_event(&self, path: &Path) -> Option<Event> {
        self.active.contains_key(path.parent()?).then(|| {
            Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Any)))
                .add_path(path.to_owned())
        })
    }
}

/// FSEvents replaces its stream once per batch, and can fail to start the
/// replacement after accepting every path.
#[derive(Default)]
struct StreamWatcher {
    paths: LimitedWatcher,
    batches: usize,
    submitted: usize,
    fail_to_start: bool,
}

impl Watcher for StreamWatcher {
    fn new<F: notify::EventHandler>(_: F, _: notify::Config) -> notify::Result<Self> {
        Ok(Self::default())
    }

    fn watch(&mut self, path: &Path, mode: RecursiveMode) -> notify::Result<()> {
        self.batches += 1;
        self.paths.watch(path, mode)
    }

    fn unwatch(&mut self, path: &Path) -> notify::Result<()> {
        self.batches += 1;
        self.paths.unwatch(path)
    }

    fn update_paths(&mut self, operations: Vec<PathOp>) -> Result<(), notify::UpdatePathsError> {
        self.batches += 1;
        self.submitted += operations.len();
        self.paths.update_paths(operations)?;
        if !self.fail_to_start {
            return Ok(());
        }
        Err(notify::UpdatePathsError::new(
            notify::Error::generic("unable to start FSEvent stream"),
            None,
            Vec::new(),
        ))
    }

    fn kind() -> notify::WatcherKind {
        notify::WatcherKind::NullWatcher
    }
}

#[test]
fn a_repository_is_registered_in_batches_and_again_after_its_stream_stops() {
    let directory = tempfile::tempdir().unwrap();
    let paths = (0..40)
        .map(|index| directory.path().join(index.to_string()))
        .collect::<Vec<_>>();
    for path in &paths {
        std::fs::create_dir(path).unwrap();
    }
    let (first, second) = (ProjectId::new(), ProjectId::new());
    let desired = paths
        .iter()
        .map(|path| (path.clone(), RecursiveMode::NonRecursive))
        .collect::<BTreeMap<_, _>>();
    let metadata = BTreeSet::from([paths[0].clone(), paths[1].clone()]);
    let owners = paths
        .iter()
        .map(|path| (path.clone(), BTreeSet::from([first])))
        .chain([(paths[1].clone(), BTreeSet::from([second]))])
        .collect::<BTreeMap<_, _>>();
    let mut watcher = StreamWatcher {
        paths: LimitedWatcher {
            capacity: paths.len(),
            ..Default::default()
        },
        ..Default::default()
    };
    let mut registered = BTreeMap::new();
    let mut pass = |watcher: &mut StreamWatcher, all, desired: &BTreeMap<_, _>| {
        let mut failures = BTreeMap::new();
        watcher.batches = 0;
        reconcile(
            watcher,
            &mut registered,
            &mut BTreeMap::new(),
            desired,
            &metadata,
            &owners,
            &Rearm {
                all,
                paths: BTreeSet::new(),
            },
            &mut failures,
        );
        (
            registered.len(),
            failures.into_keys().collect::<BTreeSet<_>>(),
        )
    };

    assert_eq!(pass(&mut watcher, false, &desired), (40, BTreeSet::new()));
    assert_eq!(watcher.batches, 2, "metadata, then content");
    assert_eq!(pass(&mut watcher, false, &desired), (40, BTreeSet::new()));
    assert_eq!(watcher.batches, 0, "nothing changed");
    assert_eq!(pass(&mut watcher, true, &desired), (40, BTreeSet::new()));
    assert_eq!(watcher.batches, 3, "one more to release them");

    // Removing one directory stops delivery for every project.
    let mut fewer = desired.clone();
    fewer.remove(&paths[39]);
    watcher.fail_to_start = true;
    assert_eq!(
        pass(&mut watcher, false, &fewer),
        (0, BTreeSet::from([first, second]))
    );
    watcher.fail_to_start = false;
    assert_eq!(pass(&mut watcher, false, &fewer), (39, BTreeSet::new()));

    // Refusing every directory costs no more than two tries of each.
    watcher.paths.active.clear();
    watcher.paths.capacity = 0;
    watcher.submitted = 0;
    let (kept, failed) = pass(&mut watcher, true, &fewer);
    assert_eq!((kept, failed), (0, BTreeSet::from([first, second])));
    assert!(watcher.submitted <= 4 * 39, "{}", watcher.submitted);
}

#[test]
fn registration_retries_a_directory_replaced_while_installing_its_watch() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("pending-admin");
    std::fs::create_dir(&path).unwrap();
    let id = ProjectId::new();
    let desired = BTreeMap::from([(path.clone(), RecursiveMode::NonRecursive)]);
    let metadata = BTreeSet::from([path.clone()]);
    let owners = BTreeMap::from([(path.clone(), BTreeSet::from([id]))]);
    let mut pending = Pending::default();
    let mut registered = BTreeMap::new();
    let mut watcher = LimitedWatcher {
        capacity: 1,
        replace_after_watch: Some(path.clone()),
        ..Default::default()
    };

    let failures = registered_transition(
        &mut pending,
        &mut watcher,
        &mut registered,
        &desired,
        &metadata,
        &owners,
    );
    assert!(failures.contains_key(&id));
    assert!(!registered.contains_key(&path));
    assert!(!watcher.active.contains_key(&path));

    let failures = registered_transition(
        &mut pending,
        &mut watcher,
        &mut registered,
        &desired,
        &metadata,
        &owners,
    );
    assert!(failures.is_empty());
    assert!(registered[&path].acquired);
    assert_eq!(watcher.attempts, vec![path.clone(), path]);
}

#[test]
fn registration_overflow_and_rearm_only_invalidate_affected_watches() {
    use notify::event::Flag;

    let directory = tempfile::tempdir().unwrap();
    let mut project = project(directory.path());
    project.worktrees[1].interest = Interest::Metadata;
    project.worktrees[1].census = Census::default();
    project.worktrees.push(Worktree {
        id: WorktreeId::new(),
        root: directory.path().join("third"),
        git_dir: project.common_dir.join("worktrees/third"),
        ..project.worktrees[0].clone()
    });
    for worktree in &project.worktrees {
        std::fs::create_dir_all(worktree.root.join("src")).unwrap();
        std::fs::create_dir_all(&worktree.git_dir).unwrap();
    }
    let primary = project.worktrees[0].id;
    let metadata_only = project.worktrees[1].id;
    let expected = BTreeSet::from([primary, project.worktrees[2].id]);
    let (wake, woken) = mpsc::sync_channel(1);
    let (handler, incoming) = mpsc::channel();
    let watcher = Monitor::with_watcher(
        move || {
            let _ = wake.try_send(());
        },
        Some(DEFAULT_DIRECTORY_BUDGET),
        move |emit| {
            assert!(handler.send(emit).is_ok());
            Ok(LimitedWatcher {
                capacity: 32,
                ..Default::default()
            })
        },
    )
    .unwrap();
    let monitor = (watcher, woken);
    let mut emit = incoming.recv_timeout(Duration::from_secs(5)).unwrap();
    let id = project.id;
    let project = Arc::new(project);
    let recovering = |change: &Change| {
        assert!(change.rescan && change.topology && change.membership);
        assert!(change.references && change.configuration);
    };

    monitor.0.configure(vec![project.clone()]);
    wait_for(&monitor, id, "first registration", |change| {
        assert_eq!(change.coverage, Some(true));
        recovering(change);
        assert_eq!(
            change.worktrees,
            project
                .worktrees
                .iter()
                .map(|worktree| worktree.id)
                .collect()
        );
        true
    });

    let source = project.worktrees[0].root.join("src");
    let old_source = std::fs::File::open(&source).unwrap();
    std::fs::remove_dir(&source).unwrap();
    std::fs::create_dir(&source).unwrap();
    monitor.0.configure(vec![project.clone()]);
    wait_for(&monitor, id, "replaced directory watch", |change| {
        assert!(!change.rescan && !change.topology && !change.references);
        assert_eq!(change.worktrees, BTreeSet::from([primary]));
        true
    });
    drop(old_source);

    emit(Ok(Event::new(EventKind::Other).set_flag(Flag::Rescan)));
    wait_for(&monitor, id, "overflow", |change| {
        assert_eq!(change.coverage, None);
        recovering(change);
        assert_eq!(change.worktrees, expected);
        true
    });

    emit(Err(notify::Error::generic("fixture backend fault")));
    wait_for(&monitor, id, "backend fault", |change| {
        assert_eq!(change.coverage, Some(false));
        assert!(change.recoverable);
        recovering(change);
        assert_eq!(change.worktrees, expected);
        true
    });
    monitor.0.configure(vec![project]);
    wait_for(&monitor, id, "full rearm", |change| {
        assert_eq!(change.coverage, Some(true));
        recovering(change);
        // Operations may have started while its direct administrative
        // watch was down, even for a checkout without content watches.
        let mut rearmed = expected.clone();
        rearmed.insert(metadata_only);
        assert_eq!(change.worktrees, rearmed);
        true
    });
}

fn registered_transition(
    pending: &mut Pending,
    watcher: &mut LimitedWatcher,
    registered: &mut BTreeMap<PathBuf, RegisteredPath>,
    desired: &BTreeMap<PathBuf, RecursiveMode>,
    metadata: &BTreeSet<PathBuf>,
    owners: &BTreeMap<PathBuf, BTreeSet<ProjectId>>,
) -> BTreeMap<ProjectId, String> {
    let watches = WatchOwners::new(
        desired,
        Arc::new(owners.clone()),
        std::mem::take(&mut pending.watches.covered),
    );
    let (rearm, _) = pending.rearm(watches);
    let mut failures = BTreeMap::new();
    let mut unadmitted = std::mem::take(&mut watcher.unadmitted);
    reconcile(
        watcher,
        registered,
        &mut unadmitted,
        desired,
        metadata,
        owners,
        &rearm,
        &mut failures,
    );
    watcher.unadmitted = unadmitted;
    pending.retain_failures(&mut failures);
    failures
}

#[test]
fn directory_lifetime_events_rearm_the_same_identity_for_all_recursive_owners() {
    let directory = tempfile::tempdir().unwrap();
    let outer = directory.path().join("outer");
    let inner = outer.join("nested");
    let metadata = inner.join("project.git");
    let unrelated = directory.path().join("unrelated");
    for path in [&metadata, &unrelated] {
        std::fs::create_dir_all(path).unwrap();
    }
    let projects = [(); 4].map(|_| {
        let project = Arc::new(project(directory.path()));
        (project.id, project)
    });
    let [(a, _), (b, _), (c, _), (d, _)] = &projects;
    let [a, b, c, d] = [*a, *b, *c, *d];
    let mut registrations = Registrations {
        desired: BTreeMap::from([
            (outer.clone(), RecursiveMode::Recursive),
            (inner.clone(), RecursiveMode::Recursive),
            (metadata.clone(), RecursiveMode::NonRecursive),
            (unrelated.clone(), RecursiveMode::NonRecursive),
        ]),
        metadata: BTreeSet::from([metadata.clone(), unrelated.clone()]),
        owners: BTreeMap::from([
            (outer.clone(), BTreeSet::from([a])),
            (inner.clone(), BTreeSet::from([b])),
            (metadata, BTreeSet::from([c])),
            (unrelated.clone(), BTreeSet::from([d])),
        ]),
        ..Registrations::default()
    };
    let covered = registrations.combine_overlapping_watches();
    let Registrations {
        desired,
        metadata,
        owners,
        ..
    } = registrations;
    assert_eq!(owners[&outer], BTreeSet::from([a, b, c]));
    assert_eq!(metadata, BTreeSet::from([outer.clone(), unrelated.clone()]));

    let mut pending = Pending {
        projects: projects.into_iter().collect(),
        ..Pending::default()
    };
    pending.watches.covered = covered;
    let mut watcher = LimitedWatcher {
        capacity: 4,
        ..LimitedWatcher::default()
    };
    let mut registered = BTreeMap::new();
    let first = registered_transition(
        &mut pending,
        &mut watcher,
        &mut registered,
        &desired,
        &metadata,
        &owners,
    );
    assert!(first.is_empty());
    let identity = registered[&outer].identity;

    // No directory identity changes in the injected backend. An ordinary
    // file rename must not rearm the enclosing recursive registration.
    let rename = EventKind::Modify(ModifyKind::Name(notify::event::RenameMode::Both));
    pending.event(Ok(Event::new(rename)
        .add_path(outer.join(".save"))
        .add_path(outer.join("file"))));
    assert!(pending.retired.is_empty());
    let retire = Event::new(EventKind::Remove(RemoveKind::Folder)).add_path(inner);
    assert!(pending.event(Ok(retire.clone())));
    assert_eq!(pending.retired, BTreeSet::from([outer.clone()]));
    for id in [a, b, c] {
        let change = &pending.changes[&id];
        assert_eq!(change.coverage, Some(false));
        assert!(change.recoverable && change.topology && change.membership);
    }
    assert!(!pending.changes.contains_key(&d));

    watcher.fail.insert(outer.clone());
    watcher.attempts.clear();
    let failure = registered_transition(
        &mut pending,
        &mut watcher,
        &mut registered,
        &desired,
        &metadata,
        &owners,
    );
    assert_eq!(
        failure.keys().copied().collect::<BTreeSet<_>>(),
        BTreeSet::from([a, b, c])
    );
    assert_eq!(watcher.attempts, [outer.clone()]);
    assert!(registered.contains_key(&unrelated));

    watcher.fail.clear();
    let retry = registered_transition(
        &mut pending,
        &mut watcher,
        &mut registered,
        &desired,
        &metadata,
        &owners,
    );
    assert!(retry.is_empty());
    assert_eq!(registered[&outer].identity, identity);
    assert!(registered[&outer].acquired);
    // A lifetime event received while the new native registration was
    // in flight must defeat its healthy acknowledgement.
    assert!(pending.event(Ok(retire)));
    let mut failures = BTreeMap::new();
    pending.retain_failures(&mut failures);
    assert_eq!(
        failures.keys().copied().collect::<BTreeSet<_>>(),
        BTreeSet::from([a, b, c])
    );
}

#[test]
fn missing_recovery_anchors_leave_metadata_polled_until_they_return() {
    let directory = tempfile::tempdir().unwrap();
    let removed = directory.path().join("removed");
    let mut neighbor = project(directory.path());
    neighbor.worktrees.truncate(1);
    std::fs::create_dir_all(&neighbor.common_dir).unwrap();
    let mut project = project(&removed);
    project.worktrees.truncate(1);
    let id = project.id;
    let common = project.common_dir.clone();
    let projects = BTreeMap::from([(id, Arc::new(project)), (neighbor.id, Arc::new(neighbor))]);
    let absent = Registrations::within(&projects, DEFAULT_DIRECTORY_BUDGET);
    assert_eq!(
        absent.desired[directory.path()],
        RecursiveMode::NonRecursive
    );
    assert_eq!(absent.missing_anchors, BTreeSet::from([id]));
    std::fs::create_dir_all(&common).unwrap();
    let restored = Registrations::within(&projects, DEFAULT_DIRECTORY_BUDGET);
    assert!(restored.missing_anchors.is_empty());
    assert!(restored.desired.contains_key(&common));
}

#[test]
fn acquired_recursive_coverage_catches_up_the_owner_of_replaced_watches() {
    let directory = tempfile::tempdir().unwrap();
    let mut outer = project(&directory.path().join("outer"));
    outer.worktrees.truncate(1);
    let refs = outer.common_dir.join("refs");
    let mut nested = project(&directory.path().join("nested"));
    nested.worktrees.truncate(1);
    nested.common_dir = refs.join("group/remote.git");
    nested.worktrees[0].git_dir = nested.common_dir.clone();
    for path in [&nested.common_dir, &nested.worktrees[0].root, &refs] {
        std::fs::create_dir_all(path).unwrap();
    }
    let id = nested.id;
    let nested = Arc::new(nested);
    let (wake, changed) = mpsc::sync_channel(1);
    let monitor = Monitor::with_watcher(
        move || {
            let _ = wake.try_send(());
        },
        Some(DEFAULT_DIRECTORY_BUDGET),
        |_| {
            Ok(LimitedWatcher {
                capacity: 32,
                ..LimitedWatcher::default()
            })
        },
    )
    .unwrap();
    let next = || {
        changed.recv_timeout(Duration::from_secs(5)).unwrap();
        monitor.drain().remove(&id).unwrap()
    };
    monitor.configure(vec![nested.clone()]);
    assert_eq!(next().coverage, Some(true));
    monitor.configure(vec![Arc::new(outer), nested.clone()]);
    let catch_up = next();
    assert_eq!(catch_up.coverage, Some(true));
    assert!(catch_up.references && catch_up.rescan && catch_up.topology);
    monitor.configure(vec![nested]);
    let catch_up = next();
    assert_eq!(catch_up.coverage, Some(true));
    assert!(catch_up.references && catch_up.rescan && catch_up.topology);
}

#[test]
fn recursive_ancestor_cannot_hide_an_unobserved_metadata_return() {
    let directory = tempfile::tempdir().unwrap();
    let mut outer = project(&directory.path().join("outer"));
    outer.worktrees.truncate(1);
    let refs = outer.common_dir.join("refs");
    let mut nested = project(&directory.path().join("nested"));
    nested.worktrees.truncate(1);
    nested.worktrees[0].git_dir = refs.join("group/private");
    for path in [&nested.common_dir, &refs] {
        std::fs::create_dir_all(path).unwrap();
    }
    let id = nested.id;
    let private = nested.worktrees[0].git_dir.clone();
    let projects = BTreeMap::from([(outer.id, Arc::new(outer)), (id, Arc::new(nested))]);
    let absent = Registrations::within(&projects, DEFAULT_DIRECTORY_BUDGET);
    assert_eq!(absent.desired[&refs], RecursiveMode::Recursive);
    assert_eq!(absent.missing_anchors, BTreeSet::from([id]));
    std::fs::create_dir_all(private).unwrap();
    let restored = Registrations::within(&projects, DEFAULT_DIRECTORY_BUDGET);
    assert!(restored.missing_anchors.is_empty());
}

#[test]
fn another_projects_missing_directory_cannot_act_as_a_recovery_anchor() {
    let directory = tempfile::tempdir().unwrap();
    let mut outer = project(&directory.path().join("outer"));
    outer.worktrees.truncate(1);
    let mut nested = project(&directory.path().join("nested"));
    nested.worktrees.truncate(1);
    nested.worktrees[0].git_dir = outer.common_dir.join("external");
    std::fs::create_dir_all(&outer.worktrees[0].root).unwrap();
    std::fs::create_dir_all(&nested.common_dir).unwrap();
    let id = nested.id;
    let projects = BTreeMap::from([(outer.id, Arc::new(outer)), (id, Arc::new(nested))]);
    let absent = Registrations::within(&projects, DEFAULT_DIRECTORY_BUDGET);
    assert_eq!(absent.missing_anchors, BTreeSet::from([id]));
}

#[test]
fn native_registration_attempts_all_metadata_before_lexically_earlier_content() {
    let directory = tempfile::tempdir().unwrap();
    let projects = ["a", "z"]
        .map(|name| {
            let mut project = project(&directory.path().join(name));
            project.worktrees.truncate(1);
            std::fs::create_dir_all(project.worktrees[0].root.join("src")).unwrap();
            std::fs::create_dir_all(project.common_dir.join("refs")).unwrap();
            std::fs::create_dir_all(project.common_dir.join("worktrees")).unwrap();
            (project.id, Arc::new(project))
        })
        .into_iter()
        .collect::<BTreeMap<_, _>>();
    let plan = Registrations::within(&projects, DEFAULT_DIRECTORY_BUDGET);
    let a_content = directory.path().join("a/first/src");
    let z_metadata = directory.path().join("z/first/.git");
    assert!(
        a_content < z_metadata,
        "the map alone would admit A content first"
    );
    assert!(plan.metadata.contains(&z_metadata));
    assert!(plan.desired.contains_key(&a_content));
    let mut watcher = LimitedWatcher {
        capacity: plan.metadata.len(),
        ..Default::default()
    };
    let mut registered = BTreeMap::new();
    let mut failures = BTreeMap::new();
    reconcile(
        &mut watcher,
        &mut registered,
        &mut BTreeMap::new(),
        &plan.desired,
        &plan.metadata,
        &plan.owners,
        &Rearm::default(),
        &mut failures,
    );
    assert!(
        watcher.attempts[..plan.metadata.len()]
            .iter()
            .all(|p| plan.metadata.contains(p))
    );
    assert!(plan.metadata.iter().all(|p| registered.contains_key(p)));
    assert_eq!(
        watcher.active.keys().cloned().collect::<BTreeSet<_>>(),
        plan.metadata
    );
    assert!(!registered.contains_key(&a_content));
    assert_eq!(
        failures.len(),
        projects.len(),
        "content owners retain polling fallback"
    );
    assert!(
        watcher.removals.iter().all(|p| !plan.metadata.contains(p)),
        "a refused content watch must not remove healthy metadata"
    );
}

#[test]
fn new_metadata_can_preempt_retained_content_only_after_a_native_quota_refusal() {
    let directory = tempfile::tempdir().unwrap();
    let content = directory.path().join("a-content");
    let old_meta = directory.path().join("z-metadata");
    let new_meta = directory.path().join("y-new-metadata");
    for p in [&content, &old_meta, &new_meta] {
        std::fs::create_dir(p).unwrap();
    }
    let id = ProjectId::new();
    let mut desired = BTreeMap::from([
        (content.clone(), RecursiveMode::NonRecursive),
        (old_meta.clone(), RecursiveMode::NonRecursive),
    ]);
    let mut metadata = BTreeSet::from([old_meta.clone()]);
    let mut owners = desired
        .keys()
        .map(|p| (p.clone(), BTreeSet::from([id])))
        .collect::<BTreeMap<_, _>>();
    let mut watcher = LimitedWatcher {
        capacity: 2,
        ..Default::default()
    };
    let mut registered = BTreeMap::new();
    let mut pending = Pending::default();
    assert!(
        registered_transition(
            &mut pending,
            &mut watcher,
            &mut registered,
            &desired,
            &metadata,
            &owners
        )
        .is_empty()
    );
    assert!(watcher.removals.is_empty());
    desired.insert(new_meta.clone(), RecursiveMode::NonRecursive);
    metadata.insert(new_meta.clone());
    owners.insert(new_meta.clone(), BTreeSet::from([id]));
    watcher.attempts.clear();
    let failures = registered_transition(
        &mut pending,
        &mut watcher,
        &mut registered,
        &desired,
        &metadata,
        &owners,
    );
    assert_eq!(
        watcher.attempts[..2],
        [new_meta.clone(), new_meta.clone()],
        "metadata first refuses, then succeeds after content yields capacity"
    );
    assert!(registered.contains_key(&old_meta) && registered.contains_key(&new_meta));
    assert!(!registered.contains_key(&content));
    assert!(
        failures.contains_key(&id),
        "failed content re-admission stays degraded"
    );
    assert!(watcher.removals.contains(&content));
    assert!(!watcher.removals.contains(&old_meta));
    watcher.capacity = 3;
    assert!(
        registered_transition(
            &mut pending,
            &mut watcher,
            &mut registered,
            &desired,
            &metadata,
            &owners
        )
        .is_empty()
    );
    assert!(
        registered.contains_key(&content),
        "later capacity restores content explicitly"
    );
}

#[test]
fn metadata_that_eviction_cannot_admit_stops_evicting_content() {
    let directory = tempfile::tempdir().unwrap();
    let content = directory.path().join("a-content");
    let first_metadata = directory.path().join("y-metadata");
    let second_metadata = directory.path().join("z-metadata");
    for p in [&content, &first_metadata, &second_metadata] {
        std::fs::create_dir(p).unwrap();
    }
    let id = ProjectId::new();
    let desired = BTreeMap::from([
        (content.clone(), RecursiveMode::NonRecursive),
        (first_metadata.clone(), RecursiveMode::Recursive),
        (second_metadata.clone(), RecursiveMode::Recursive),
    ]);
    let metadata = BTreeSet::from([first_metadata.clone(), second_metadata.clone()]);
    let owners = desired
        .keys()
        .map(|p| (p.clone(), BTreeSet::from([id])))
        .collect::<BTreeMap<_, _>>();
    // Each metadata root's subtree exceeds the quota however much content
    // yields, as when other processes hold most of the inotify limit.
    let mut watcher = LimitedWatcher {
        capacity: 2,
        fail: metadata.clone(),
        ..Default::default()
    };
    let mut registered = BTreeMap::new();
    let mut pending = Pending::default();
    let mut transition = |watcher: &mut LimitedWatcher, registered: &mut BTreeMap<_, _>| {
        watcher.removals.clear();
        watcher.attempts.clear();
        registered_transition(
            &mut pending,
            watcher,
            registered,
            &desired,
            &metadata,
            &owners,
        )
    };
    // Nothing is registered to evict yet; content then fills capacity.
    assert!(transition(&mut watcher, &mut registered).contains_key(&id));
    assert!(registered.contains_key(&content));
    assert!(watcher.unadmitted.is_empty());
    // The retry evicts content once, for the first metadata path; neither
    // fits, and content is admitted again.
    assert!(transition(&mut watcher, &mut registered).contains_key(&id));
    assert_eq!(
        watcher.removals.iter().filter(|p| **p == content).count(),
        1
    );
    assert!(registered.contains_key(&content));
    assert_eq!(
        watcher.unadmitted.keys().cloned().collect::<BTreeSet<_>>(),
        metadata,
        "the second path is not left to evict everything next time"
    );
    for _ in 0..3 {
        assert!(
            transition(&mut watcher, &mut registered).contains_key(&id),
            "the metadata stays uncovered"
        );
        assert_eq!(
            watcher.attempts,
            vec![first_metadata.clone(), second_metadata.clone()],
            "a retry tries each metadata path once and leaves content registered"
        );
        assert!(!watcher.removals.contains(&content));
        assert!(registered.contains_key(&content));
    }
    // Capacity can return elsewhere, so eviction is tried again later.
    for at in watcher.unadmitted.values_mut() {
        *at = Instant::now() - EVICTION_RETRY;
    }
    assert!(transition(&mut watcher, &mut registered).contains_key(&id));
    assert!(watcher.removals.contains(&content));
    assert_eq!(watcher.unadmitted.len(), 2);
    // Once the watches fit, the memory is settled.
    watcher.fail.clear();
    watcher.capacity = 3;
    assert!(transition(&mut watcher, &mut registered).is_empty());
    assert!(watcher.unadmitted.is_empty());
}

#[test]
fn recursive_quota_rearm_preserves_unrelated_watches_and_newer_faults() {
    let directory = tempfile::tempdir().unwrap();
    let project = Arc::new(project(directory.path()));
    let id = project.id;
    let common = project.common_dir.clone();
    let refs = common.join("refs");
    let content = directory.path().join("unrelated-content");
    let other_metadata = directory.path().join("another/.git");
    for path in [&common, &refs, &content, &other_metadata] {
        std::fs::create_dir_all(path).unwrap();
    }
    let desired = BTreeMap::from([
        (common.clone(), RecursiveMode::NonRecursive),
        (refs.clone(), RecursiveMode::Recursive),
        (other_metadata.clone(), RecursiveMode::NonRecursive),
        (content.clone(), RecursiveMode::NonRecursive),
    ]);
    let metadata = BTreeSet::from([common.clone(), refs.clone(), other_metadata.clone()]);
    let owners = desired
        .keys()
        .map(|p| (p.clone(), BTreeSet::from([id])))
        .collect::<BTreeMap<_, _>>();
    let mut pending = Pending::default();
    pending.projects.insert(id, project);
    let mut watcher = LimitedWatcher {
        capacity: 4,
        ..Default::default()
    };
    let mut registered = BTreeMap::new();
    assert!(
        registered_transition(
            &mut pending,
            &mut watcher,
            &mut registered,
            &desired,
            &metadata,
            &owners
        )
        .is_empty()
    );
    let quota =
        || notify::Error::new(notify::ErrorKind::MaxFilesWatch).add_path(refs.join("new/deeper"));
    for _ in 0..10_000 {
        pending.event(Err(quota()));
    }
    assert_eq!(pending.quota_rearm, BTreeSet::from([refs.clone()]));
    assert!(!pending.faulted);
    assert_eq!(pending.changes[&id].coverage, Some(false));
    watcher.fail.insert(refs.clone());
    watcher.removals.clear();
    let failures = registered_transition(
        &mut pending,
        &mut watcher,
        &mut registered,
        &desired,
        &metadata,
        &owners,
    );
    assert!(failures.contains_key(&id));
    assert!(
        !registered.contains_key(&refs) && !watcher.active.contains_key(&refs),
        "the backend's partial recursive install was removed for a clean retry"
    );
    assert!(registered.contains_key(&common) && registered.contains_key(&content));
    assert!(registered.contains_key(&other_metadata));
    assert!(
        !watcher.removals.contains(&common) && !watcher.removals.contains(&other_metadata),
        "quota repair never tears down unrelated healthy metadata"
    );
    // Metadata quota refusal may yield content capacity, but content must
    // actually be admitted again before reporting it healthy.
    assert!(watcher.active.contains_key(&content));
    watcher.fail.clear();
    let (rearm, _) = pending.rearm(WatchOwners::new(
        &desired,
        Arc::new(owners.clone()),
        BTreeMap::new(),
    ));
    let mut failures = BTreeMap::new();
    reconcile(
        &mut watcher,
        &mut registered,
        &mut BTreeMap::new(),
        &desired,
        &metadata,
        &owners,
        &rearm,
        &mut failures,
    );
    assert!(failures.is_empty() && registered.contains_key(&refs));
    // An async expansion error can arrive after the native call but before
    // the coordinator publishes coverage. It must defeat that success.
    pending.event(Err(quota()));
    pending.retain_failures(&mut failures);
    assert!(failures.contains_key(&id));
    watcher.attempts.clear();
    assert!(
        registered_transition(
            &mut pending,
            &mut watcher,
            &mut registered,
            &desired,
            &metadata,
            &owners
        )
        .is_empty()
    );
    assert_eq!(watcher.attempts, [refs.clone()]);
    pending.event(Err(quota()));
    let reduced = BTreeMap::from([
        (common.clone(), RecursiveMode::NonRecursive),
        (other_metadata.clone(), RecursiveMode::NonRecursive),
        (content.clone(), RecursiveMode::NonRecursive),
    ]);
    assert!(
        registered_transition(
            &mut pending,
            &mut watcher,
            &mut registered,
            &reduced,
            &metadata,
            &owners
        )
        .is_empty()
    );
    assert!(pending.quota_rearm.is_empty() && !pending.watches.recursive.contains(&refs));
    assert!(
        !registered.contains_key(&refs),
        "removed topology retires its fault and watch"
    );
    assert!(registered.contains_key(&common) && registered.contains_key(&content));
}

#[test]
fn quota_aborted_batch_repairs_other_recursive_roots_before_clearing_polling() {
    let directory = tempfile::tempdir().unwrap();
    let a = Arc::new(project(&directory.path().join("a")));
    let b = Arc::new(project(&directory.path().join("b")));
    let a_refs = a.common_dir.join("refs");
    let b_refs = b.common_dir.join("refs");
    let mut desired = BTreeMap::new();
    let mut owners = BTreeMap::new();
    for (project, refs) in [(&a, &a_refs), (&b, &b_refs)] {
        std::fs::create_dir_all(refs).unwrap();
        for (path, mode) in [
            (&project.common_dir, RecursiveMode::NonRecursive),
            (refs, RecursiveMode::Recursive),
        ] {
            desired.insert(path.clone(), mode);
            owners.insert(path.clone(), BTreeSet::from([project.id]));
        }
    }
    let metadata = desired.keys().cloned().collect();
    let mut pending = Pending::default();
    pending.projects.insert(a.id, a.clone());
    pending.projects.insert(b.id, b.clone());
    let mut watcher = LimitedWatcher {
        capacity: 4,
        walk_recursive: true,
        ..Default::default()
    };
    let mut registered = BTreeMap::new();
    assert!(
        registered_transition(
            &mut pending,
            &mut watcher,
            &mut registered,
            &desired,
            &metadata,
            &owners,
        )
        .is_empty()
    );

    let a_new = a_refs.join("new-a");
    let b_new = b_refs.join("new-b");
    for path in [&a_new, &b_new] {
        std::fs::create_dir(path).unwrap();
    }
    watcher.attempts.clear();
    let error = watcher
        .expand_batch(&[a_new.clone(), b_new.clone()])
        .unwrap_err();
    assert!(matches!(error.kind, notify::ErrorKind::MaxFilesWatch));
    assert_eq!(error.paths, [a_new]);
    assert_eq!(watcher.attempts.len(), 1, "B's expansion was skipped");
    let later_ref = b_new.join("later-branch");
    assert!(watcher.file_event(&later_ref).is_none());
    pending.event(Err(error));

    watcher.removals.clear();
    let failures = registered_transition(
        &mut pending,
        &mut watcher,
        &mut registered,
        &desired,
        &metadata,
        &owners,
    );
    assert!(
        failures.contains_key(&b.id),
        "B must retain polling while its skipped descendant cannot be installed"
    );
    assert!(!registered.contains_key(&b_refs));
    for project in [&a, &b] {
        assert!(registered.contains_key(&project.common_dir));
        assert!(!watcher.removals.contains(&project.common_dir));
    }

    watcher.capacity = 6;
    assert!(
        registered_transition(
            &mut pending,
            &mut watcher,
            &mut registered,
            &desired,
            &metadata,
            &owners,
        )
        .is_empty(),
        "coverage can recover once both recursive subtrees are installed"
    );
    std::fs::write(&later_ref, "fixture-ref").unwrap();
    let event = watcher.file_event(&later_ref).unwrap();
    assert!(b.change(&event).unwrap().references);
}

#[test]
fn unknown_quota_error_rebuilds_every_watch_on_the_next_registration() {
    let directory = tempfile::tempdir().unwrap();
    let project = Arc::new(project(directory.path()));
    let id = project.id;
    let path = project.common_dir.clone();
    std::fs::create_dir_all(&path).unwrap();
    let desired = BTreeMap::from([(path.clone(), RecursiveMode::NonRecursive)]);
    let metadata = BTreeSet::from([path.clone()]);
    let owners = BTreeMap::from([(path.clone(), BTreeSet::from([id]))]);
    let mut pending = Pending::default();
    pending.projects.insert(id, project.clone());
    let mut registered = BTreeMap::new();
    let mut watcher = LimitedWatcher {
        capacity: 1,
        ..Default::default()
    };
    assert!(
        registered_transition(
            &mut pending,
            &mut watcher,
            &mut registered,
            &desired,
            &metadata,
            &owners
        )
        .is_empty()
    );
    for error in [
        notify::Error::new(notify::ErrorKind::MaxFilesWatch),
        notify::Error::new(notify::ErrorKind::MaxFilesWatch)
            .add_path(directory.path().join("unknown")),
    ] {
        // An unattributed fault arriving while registration runs without
        // the Pending lock keeps that pass from claiming coverage.
        let (rearm, _) = pending.rearm(WatchOwners::new(
            &desired,
            Arc::new(owners.clone()),
            BTreeMap::new(),
        ));
        let mut failures = BTreeMap::new();
        reconcile(
            &mut watcher,
            &mut registered,
            &mut BTreeMap::new(),
            &desired,
            &metadata,
            &owners,
            &rearm,
            &mut failures,
        );
        pending.event(Err(error));
        pending.retain_failures(&mut failures);
        assert!(failures.contains_key(&id));
        assert_eq!(pending.quota_unknown, BTreeSet::from([id]));

        // The next registration cannot tell which watch the fault cost,
        // so it rebuilds every one rather than polling until close.
        watcher.removals.clear();
        watcher.attempts.clear();
        assert!(
            registered_transition(
                &mut pending,
                &mut watcher,
                &mut registered,
                &desired,
                &metadata,
                &owners
            )
            .is_empty(),
            "a complete rebuild restores coverage"
        );
        assert_eq!(watcher.removals, vec![path.clone()]);
        assert_eq!(watcher.attempts, vec![path.clone()]);
        assert!(registered.contains_key(&path));
        assert!(pending.quota_unknown.is_empty());
    }
    // Healthy registrations are kept once the fault is settled.
    watcher.removals.clear();
    assert!(
        registered_transition(
            &mut pending,
            &mut watcher,
            &mut registered,
            &desired,
            &metadata,
            &owners
        )
        .is_empty()
    );
    assert!(watcher.removals.is_empty());
}

#[test]
fn generic_faults_still_rearm_all_and_post_watch_identity_failure_is_not_coverage() {
    let directory = tempfile::tempdir().unwrap();
    let project = Arc::new(project(directory.path()));
    let id = project.id;
    let common = project.common_dir.clone();
    let content = directory.path().join("content");
    for path in [&common, &content] {
        std::fs::create_dir_all(path).unwrap();
    }
    let desired = BTreeMap::from([
        (common.clone(), RecursiveMode::NonRecursive),
        (content.clone(), RecursiveMode::NonRecursive),
    ]);
    let metadata = BTreeSet::from([common.clone()]);
    let owners = desired
        .keys()
        .map(|p| (p.clone(), BTreeSet::from([id])))
        .collect::<BTreeMap<_, _>>();
    let mut pending = Pending::default();
    pending.projects.insert(id, project);
    let mut registered = BTreeMap::new();
    let mut watcher = LimitedWatcher {
        capacity: 2,
        ..Default::default()
    };
    assert!(
        registered_transition(
            &mut pending,
            &mut watcher,
            &mut registered,
            &desired,
            &metadata,
            &owners
        )
        .is_empty()
    );
    pending.event(Err(notify::Error::io(std::io::Error::other(
        "backend failure",
    ))));
    watcher.removals.clear();
    watcher.attempts.clear();
    assert!(
        registered_transition(
            &mut pending,
            &mut watcher,
            &mut registered,
            &desired,
            &metadata,
            &owners
        )
        .is_empty()
    );
    assert_eq!(
        watcher.removals.iter().cloned().collect::<BTreeSet<_>>(),
        desired.keys().cloned().collect::<BTreeSet<_>>()
    );
    assert_eq!(watcher.attempts.len(), 2);
    pending.event(Err(notify::Error::io(std::io::Error::other(
        "backend failure",
    ))));
    watcher.remove_after_watch = Some(content.clone());
    let failures = registered_transition(
        &mut pending,
        &mut watcher,
        &mut registered,
        &desired,
        &metadata,
        &owners,
    );
    assert!(failures.contains_key(&id));
    assert!(!registered.contains_key(&content) && !watcher.active.contains_key(&content));
    assert!(registered.contains_key(&common));
    std::fs::create_dir(&content).unwrap();
    watcher.remove_after_watch = None;
    assert!(
        registered_transition(
            &mut pending,
            &mut watcher,
            &mut registered,
            &desired,
            &metadata,
            &owners
        )
        .is_empty()
    );
    assert!(registered.contains_key(&content));
}

#[test]
fn planned_refusals_are_unrecoverable_and_backend_faults_recoverable() {
    let directory = tempfile::tempdir().unwrap();
    let mut project = project(directory.path());
    project.worktrees.truncate(1);
    std::fs::create_dir_all(project.worktrees[0].root.join("src")).unwrap();
    std::fs::create_dir_all(&project.common_dir).unwrap();
    // The plan itself asks to be polled, as on a network filesystem.
    project.polling = Some("network or FUSE filesystem".into());
    let (wake, woken) = mpsc::sync_channel(1);
    let monitor = (
        Monitor::start(move || {
            let _ = wake.try_send(());
        })
        .unwrap(),
        woken,
    );
    monitor.0.configure(vec![Arc::new(project.clone())]);
    wait_for(&monitor, project.id, "a polled plan", |change| {
        change.coverage == Some(false) && !change.recoverable
    });
    // A backend fault, by contrast, may clear on a later registration.
    let mut pending = Pending::default();
    pending
        .projects
        .insert(project.id, Arc::new(project.clone()));
    pending.event(Err(notify::Error::io(std::io::Error::other(
        "backend failure",
    ))));
    let change = &pending.changes[&project.id];
    assert_eq!(change.coverage, Some(false));
    assert!(change.recoverable);
}

#[test]
fn staging_committing_and_switching_branches_arrive_without_open_events() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap().join("repository");
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/main.rs"), "first").unwrap();
    git(&root, &["init", "-q"]);
    git(&root, &["add", "."]);
    git(&root, &["commit", "-qm", "init"]);
    let service = RepositoryService::system("git");
    let cancellation = CancellationToken::default();
    let project = Project::read_changed(
        ProjectId::new(),
        service.common_dir(&root, &cancellation).unwrap(),
        &service.list_worktrees(&root, &cancellation).unwrap(),
        &cancellation,
        None,
        &BTreeSet::new(),
    )
    .unwrap();
    let worktree = project.worktrees[0].id;
    let (wake, woken) = mpsc::sync_channel(1);
    let monitor = (
        Monitor::start(move || {
            let _ = wake.try_send(());
        })
        .unwrap(),
        woken,
    );
    monitor.0.configure(vec![Arc::new(project.clone())]);
    wait_for(&monitor, project.id, "initial configuration", |change| {
        change.coverage == Some(true) && change.error.is_none()
    });
    // Each Git operation replaces its files by renaming a lock into place.
    let settle = || {
        thread::sleep(Duration::from_millis(100));
        while monitor.1.try_recv().is_ok() {}
        monitor.0.drain();
    };
    std::fs::write(root.join("src/main.rs"), "second").unwrap();
    settle();
    git(&root, &["add", "src/main.rs"]);
    wait_for(&monitor, project.id, "staging", |change| {
        change.worktrees.contains(&worktree) && change.membership
    });
    settle();
    git(&root, &["commit", "-qm", "second"]);
    wait_for(&monitor, project.id, "committing", |change| {
        change.references
    });
    settle();
    git(&root, &["switch", "-qc", "topic"]);
    wait_for(&monitor, project.id, "switching branches", |change| {
        change.worktrees.contains(&worktree)
    });
}

/// Voluntary context switches, the times a thread slept and was woken,
/// of this process's native watcher threads, by thread ID.
#[cfg(target_os = "linux")]
fn watcher_thread_switches() -> BTreeMap<String, u64> {
    std::fs::read_dir("/proc/self/task")
        .unwrap()
        .filter_map(|task| {
            let task = task.ok()?.path();
            let name = std::fs::read_to_string(task.join("comm")).ok()?;
            if !name.starts_with("notify-rs inoti") {
                return None;
            }
            let switches = std::fs::read_to_string(task.join("status"))
                .ok()?
                .lines()
                .find_map(|line| line.strip_prefix("voluntary_ctxt_switches:"))?
                .trim()
                .parse::<u64>()
                .ok()?;
            Some((task.file_name()?.to_string_lossy().into_owned(), switches))
        })
        .collect()
}

#[test]
#[cfg(target_os = "linux")] // Measures inotify worker wakeups through procfs.
fn reading_watched_files_does_not_wake_the_watcher() {
    let directory = tempfile::tempdir().unwrap();
    let mut project = project(directory.path());
    project.worktrees.truncate(1);
    let worktree = &project.worktrees[0];
    let source = worktree.root.join("src");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::create_dir_all(&worktree.git_dir).unwrap();
    let file = source.join("main.rs");
    std::fs::write(&file, "first").unwrap();
    std::fs::write(worktree.git_dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    let others = watcher_thread_switches();
    let (wake, woken) = mpsc::sync_channel(1);
    let monitor = (
        Monitor::start(move || {
            let _ = wake.try_send(());
        })
        .unwrap(),
        woken,
    );
    monitor.0.configure(vec![Arc::new(project.clone())]);
    wait_for(&monitor, project.id, "initial configuration", |change| {
        change.coverage == Some(true) && change.error.is_none()
    });
    // This monitor's watcher thread, and any that other tests started
    // meanwhile, but none that were already running.
    let mut before = watcher_thread_switches();
    before.retain(|thread, _| !others.contains_key(thread));
    assert!(!before.is_empty(), "the watcher thread was not found");
    // What Git status and a compiler do to a checkout: open its files and
    // list its directories, many times over, without changing anything.
    for _ in 0..200 {
        std::fs::read(&file).unwrap();
        std::fs::read(worktree.git_dir.join("HEAD")).unwrap();
        std::fs::read_dir(&source).unwrap().for_each(drop);
        thread::sleep(Duration::from_millis(1));
    }
    thread::sleep(Duration::from_millis(100));
    let after = watcher_thread_switches();
    let woke: u64 = before
        .iter()
        .map(|(thread, switches)| {
            after
                .get(thread)
                .map_or(0, |after| after.saturating_sub(*switches))
        })
        .sum();
    assert!(woke < 40, "the watcher woke {woke} times for reads alone");
    // A change still arrives.
    std::fs::write(&file, "second").unwrap();
    wait_for(&monitor, project.id, "edit after reads", |change| {
        change.worktrees.contains(&worktree.id)
    });
}

#[test]
fn checkout_removed_and_plan_refresh_carry_failed_worktrees() {
    let directory = tempfile::tempdir().unwrap();
    let missing = directory.path().join("gone");
    assert!(checkout_removed(&missing));

    let not_a_dir = directory.path().join("plain-file");
    std::fs::write(&not_a_dir, "x").unwrap();
    assert!(checkout_removed(&not_a_dir));

    let repo = directory.path().canonicalize().unwrap().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    assert!(!checkout_removed(&repo));
    assert!(StatusRead::needs_rescan(None, &repo));

    // A failed refresh_plan preserves both prior retry IDs and newly changed IDs.
    let prior = WorktreeId::new();
    let newly_changed = WorktreeId::new();
    let prior_retry = BTreeSet::from([prior]);
    let record = WorktreeRecord {
        id: newly_changed,
        path: missing.clone(),
        branch: None,
        head_oid: None,
        detached: false,
        bare: false,
        lock: Default::default(),
        prunable_reason: None,
        created_at_unix_ms: None,
    };
    let refresh = Project::refresh_plan(
        ProjectId::new(),
        repo.join(".git"),
        &[record],
        BTreeSet::new(),
        &CancellationToken::default(),
        None,
        &prior_retry,
        [newly_changed],
        &|_| Interest::Metadata,
    );
    assert!(refresh.plan.is_none());
    assert!(refresh.error.is_some());
    assert_eq!(refresh.retry, BTreeSet::from([prior, newly_changed]));
}

#[test]
fn non_inspected_untracked_events_are_paced_without_waking_on_every_write() {
    use notify::event::CreateKind;

    let mut project = project(Path::new("/repo"));
    project.worktrees[0].interest = Interest::Inspected;
    project.worktrees[1].interest = Interest::Active;
    let project_id = project.id;
    let inspected_id = project.worktrees[0].id;
    let inspected_log = project.worktrees[0].root.join("src/app.log");
    let active_id = project.worktrees[1].id;
    let active_log = project.worktrees[1].root.join("src/app.log");
    let active_tracked = project.worktrees[1].root.join("src/main.rs");

    let projects = BTreeMap::from([(project_id, Arc::new(project))]);
    let roots = Pending::project_roots(&projects);
    let mut pending = Pending::with_untracked_pace(UNTRACKED_PACE);
    pending.replace_projects(projects, roots);

    let start = Instant::now();
    // First untracked write in a quiet Active worktree emits right away.
    let (notify, wake_loop) = pending.event_at(
        Ok(Event::new(EventKind::Create(CreateKind::File)).add_path(active_log.clone())),
        start,
    );
    assert!(notify);
    assert!(!wake_loop);
    assert_eq!(pending.next_untracked_deadline(), None);

    // A follow-up write before the owner drains joins the pending read without
    // waking the owner again or arming a trailing timer.
    let (notify, wake_loop) = pending.event_at(
        Ok(modified(active_log.clone())),
        start + Duration::from_millis(10),
    );
    assert!(!notify);
    assert!(!wake_loop);
    assert_eq!(pending.next_untracked_deadline(), None);

    let drained = std::mem::take(&mut pending.changes);
    assert_eq!(drained[&project_id].untracked, BTreeSet::from([active_id]));

    // Continuous ignored-log churn within UNTRACKED_PACE arms the trailing
    // timer once and never wakes the owner.
    let (notify, wake_loop) = pending.event_at(
        Ok(modified(active_log.clone())),
        start + Duration::from_secs(1),
    );
    assert!(!notify);
    assert!(wake_loop);
    assert_eq!(
        pending.next_untracked_deadline(),
        Some(start + Duration::from_millis(10) + UNTRACKED_PACE)
    );
    for tick in 2..14 {
        let (notify, wake_loop) = pending.event_at(
            Ok(modified(active_log.clone())),
            start + Duration::from_secs(tick),
        );
        assert!(!notify, "must not wake owner at +{tick}s");
        assert!(!wake_loop, "deadline unchanged at +{tick}s");
    }
    assert!(pending.changes.is_empty());

    // Nothing flushes early; flushing at the deadline delivers once and clears.
    assert!(!pending.flush_untracked(start + Duration::from_secs(14)));
    assert!(pending.flush_untracked(start + Duration::from_millis(10) + UNTRACKED_PACE));
    assert_eq!(pending.next_untracked_deadline(), None);
    let drained = std::mem::take(&mut pending.changes);
    assert_eq!(drained[&project_id].untracked, BTreeSet::from([active_id]));

    // A tracked edit during cooldown emits immediately and cancels any
    // deferred untracked timer for that worktree.
    let after_flush = start + Duration::from_secs(16);
    let (notify, wake_loop) = pending.event_at(Ok(modified(active_log.clone())), after_flush);
    assert!(!notify);
    assert!(wake_loop);
    assert!(pending.next_untracked_deadline().is_some());
    let (notify, wake_loop) = pending.event_at(
        Ok(modified(active_tracked)),
        after_flush + Duration::from_secs(1),
    );
    assert!(notify);
    assert!(!wake_loop);
    assert_eq!(pending.next_untracked_deadline(), None);
    let drained = std::mem::take(&mut pending.changes);
    assert_eq!(drained[&project_id].worktrees, BTreeSet::from([active_id]));
    assert!(drained[&project_id].untracked.is_empty());

    // Inspected worktrees stay unpaced so the Changes panel reacts promptly.
    for tick in 0..3 {
        let (notify, wake_loop) = pending.event_at(
            Ok(modified(inspected_log.clone())),
            after_flush + Duration::from_secs(2 + tick),
        );
        assert!(notify);
        assert!(!wake_loop);
        let drained = std::mem::take(&mut pending.changes);
        assert_eq!(
            drained[&project_id].untracked,
            BTreeSet::from([inspected_id])
        );
    }
}

#[test]
fn monitor_paces_non_inspected_untracked_events_and_flushes_trailing_edge() {
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    struct ManualWatcher;

    impl Watcher for ManualWatcher {
        fn new<F: notify::EventHandler>(_: F, _: notify::Config) -> notify::Result<Self> {
            unreachable!("the test installs its own handler")
        }

        fn watch(&mut self, _: &Path, _: RecursiveMode) -> notify::Result<()> {
            Ok(())
        }

        fn unwatch(&mut self, _: &Path) -> notify::Result<()> {
            Ok(())
        }

        fn kind() -> notify::WatcherKind {
            notify::WatcherKind::NullWatcher
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let mut project = project(directory.path());
    project.worktrees[0].interest = Interest::Active;
    project.worktrees[1].interest = Interest::Metadata;
    for worktree in &project.worktrees {
        std::fs::create_dir_all(worktree.root.join("src")).unwrap();
        std::fs::create_dir_all(&worktree.git_dir).unwrap();
    }
    let project_id = project.id;
    let active_id = project.worktrees[0].id;
    let active_log = project.worktrees[0].root.join("src/ignored.log");

    let handler: Arc<Mutex<Option<Box<dyn FnMut(notify::Result<Event>) + Send>>>> = Arc::default();
    let handler_slot = handler.clone();
    let wakes = Arc::new(AtomicUsize::new(0));
    let wakes_counter = wakes.clone();
    let (wake_tx, wake_rx) = mpsc::channel();
    let pace = Duration::from_millis(80);
    let monitor = Monitor::with_watcher_and_pace(
        move || {
            wakes_counter.fetch_add(1, AtomicOrdering::SeqCst);
            let _ = wake_tx.send(());
        },
        Some(DEFAULT_DIRECTORY_BUDGET),
        pace,
        move |callback| {
            *handler_slot.lock().unwrap() = Some(callback);
            Ok(ManualWatcher)
        },
    )
    .unwrap();

    monitor.configure(vec![Arc::new(project)]);
    wake_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let _ = monitor.drain();
    wakes.store(0, AtomicOrdering::SeqCst);

    let emit = |path: PathBuf| {
        handler.lock().unwrap().as_mut().unwrap()(Ok(modified(path)));
    };

    // Leading edge wakes once immediately.
    emit(active_log.clone());
    wake_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let first = monitor.drain();
    assert_eq!(first[&project_id].untracked, BTreeSet::from([active_id]));
    assert_eq!(wakes.load(AtomicOrdering::SeqCst), 1);

    // Burst inside the pace window does not wake the owner immediately, then
    // delivers a single trailing notification once the pace expires.
    for _ in 0..50 {
        emit(active_log.clone());
    }
    assert_eq!(wakes.load(AtomicOrdering::SeqCst), 1);
    wake_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let trailing = monitor.drain();
    assert_eq!(trailing[&project_id].untracked, BTreeSet::from([active_id]));
    assert_eq!(wakes.load(AtomicOrdering::SeqCst), 2);
}

#[test]
fn retiring_one_watched_directory_recovers_only_that_watched_worktree() {
    let directory = tempfile::tempdir().unwrap();
    let files = ["a/f.rs", "b/f.rs", "c/f.rs", "d/f.rs", "e/f.rs"];
    // 150 active/recent worktrees (3 top-level + 147 nested under the primary
    // checkout, matching real `.worktrees/<name>` layouts): 30 fit inside the
    // directory budget and 120 remain beyond the budget.
    let mut project = nested_checkouts(directory.path(), 147, &files);
    assert_eq!(project.worktrees.len(), 150);
    for worktree in &mut project.worktrees {
        worktree.interest = Interest::Background;
    }
    let project_id = project.id;
    let rebase_dir = project.worktrees[7].git_dir.join("rebase-merge");
    std::fs::create_dir_all(&rebase_dir).unwrap();
    project.worktrees[7].metadata = WorktreeMetadata::read(&project.worktrees[7].git_dir).unwrap();

    let project = Arc::new(project);
    let projects = BTreeMap::from([(project_id, project.clone())]);
    let metadata_count = project.metadata_paths().len();
    // Each worktree has 5 tracked subdirectories beyond its root (which is
    // already registered as metadata), so `metadata_count + 30 * 5` covers
    // exactly 30 worktrees and leaves 120 beyond the watch budget.
    let limit = metadata_count + 30 * files.len();
    let mut registrations = Registrations::within(&projects, limit);
    assert!(registrations.failures.is_empty());
    let unwatched = registrations
        .unwatched
        .get(&project_id)
        .cloned()
        .unwrap_or_default();
    assert_eq!(
        unwatched.len(),
        120,
        "120 of 150 worktrees lie beyond the watch budget"
    );

    let covered = registrations.combine_overlapping_watches();
    let watches = WatchOwners::new(
        &registrations.desired,
        Arc::new(registrations.owners.clone()),
        covered,
    );
    let mut watcher = LimitedWatcher {
        capacity: usize::MAX,
        ..LimitedWatcher::default()
    };
    let mut registered = BTreeMap::new();
    reconcile(
        &mut watcher,
        &mut registered,
        &mut BTreeMap::new(),
        &registrations.desired,
        &registrations.metadata,
        &watches.paths,
        &Rearm::default(),
        &mut registrations.failures,
    );
    assert!(registrations.failures.is_empty());

    let watched = project.watched_files(&registered, &unwatched, false);
    assert_eq!(
        watched.len(),
        30,
        "only the 30 budget-covered worktrees count as watched, not the 120 unwatched ones"
    );
    for id in &unwatched {
        assert!(!watched.contains(id));
    }

    let roots = Pending::project_roots(&projects);
    let mut pending = Pending::default();
    pending.replace_projects(projects, roots);
    pending.watches = watches;
    pending.watched_files.insert(project_id, watched.clone());

    // 1. Retiring a tracked directory in 1 nested watched worktree recovers
    // ONLY that worktree — 0 unwatched, 0 sibling watched, and not primary.
    let target_watched = &project.worktrees[5];
    assert!(watched.contains(&target_watched.id));
    let event =
        Event::new(EventKind::Remove(RemoveKind::Folder)).add_path(target_watched.root.join("a"));
    assert!(pending.retire_watches(&event, Instant::now()));
    let change = std::mem::take(&mut pending.changes)
        .remove(&project_id)
        .unwrap();
    assert_eq!(change.coverage, Some(false));
    assert!(change.recoverable);
    assert_eq!(change.worktrees, BTreeSet::from([target_watched.id]));

    // 2. Retiring a private metadata directory (e.g. rebase-merge) in 1
    // watched worktree recovers ONLY that worktree.
    let event = Event::new(EventKind::Remove(RemoveKind::Folder)).add_path(rebase_dir);
    assert!(pending.retire_watches(&event, Instant::now()));
    let change = std::mem::take(&mut pending.changes)
        .remove(&project_id)
        .unwrap();
    assert_eq!(change.worktrees, BTreeSet::from([project.worktrees[7].id]));

    // 3. Removing an unwatched (beyond-budget) worktree retires its metadata
    // watches without scheduling recovery reads for any sibling worktree.
    let target_unwatched = &project.worktrees[100];
    assert!(unwatched.contains(&target_unwatched.id));
    let event = Event::new(EventKind::Remove(RemoveKind::Folder))
        .add_path(target_unwatched.git_dir.clone());
    assert!(pending.retire_watches(&event, Instant::now()));
    let change = std::mem::take(&mut pending.changes)
        .remove(&project_id)
        .unwrap();
    assert!(
        change.worktrees.is_empty(),
        "retiring a beyond-budget worktree must not rescan any watched sibling"
    );
}

#[test]
fn monitor_retire_and_rearm_reads_only_affected_worktree_not_siblings_or_unwatched() {
    let directory = tempfile::tempdir().unwrap();
    let files = ["a/f.rs", "b/f.rs", "c/f.rs"];
    let mut project = nested_checkouts(directory.path(), 3, &files);
    assert_eq!(project.worktrees.len(), 6);
    for worktree in &mut project.worktrees {
        worktree.interest = Interest::Background;
    }
    let project_id = project.id;
    let target_id = project.worktrees[1].id;
    let target_dir = project.worktrees[1].root.join("a");
    let metadata_count = project.metadata_paths().len();
    // Covers primary + worktree[1] (2 watched); leaves worktrees[2..6] beyond budget.
    let budget = metadata_count + 2 * files.len();

    let (wake, woken) = mpsc::sync_channel(1);
    let (handler, incoming) = mpsc::channel();
    let monitor = (
        Monitor::with_watcher(
            move || {
                let _ = wake.try_send(());
            },
            Some(budget),
            move |emit| {
                assert!(handler.send(emit).is_ok());
                Ok(LimitedWatcher {
                    capacity: usize::MAX,
                    ..Default::default()
                })
            },
        )
        .unwrap(),
        woken,
    );
    let mut emit = incoming.recv_timeout(Duration::from_secs(5)).unwrap();
    let project = Arc::new(project);
    monitor.0.configure(vec![project.clone()]);
    wait_for(&monitor, project_id, "initial registration", |change| {
        assert_eq!(change.coverage, Some(false));
        assert_eq!(change.unwatched.as_ref().map(BTreeSet::len), Some(4));
        true
    });

    // Retire worktree[1]'s tracked directory: only worktree[1] is named.
    let old_dir = std::fs::File::open(&target_dir).unwrap();
    std::fs::remove_dir_all(&target_dir).unwrap();
    emit(Ok(
        Event::new(EventKind::Remove(RemoveKind::Folder)).add_path(target_dir.clone())
    ));
    wait_for(&monitor, project_id, "scoped watch retirement", |change| {
        assert_eq!(change.coverage, Some(false));
        assert!(change.recoverable);
        assert_eq!(change.worktrees, BTreeSet::from([target_id]));
        true
    });

    // Recreate the directory and reconfigure: re-arm also names only worktree[1].
    std::fs::create_dir(&target_dir).unwrap();
    monitor.0.configure(vec![project]);
    wait_for(&monitor, project_id, "scoped watch rearm", |change| {
        assert_eq!(change.coverage, Some(false));
        assert_eq!(change.worktrees, BTreeSet::from([target_id]));
        true
    });
    drop(old_dir);
}
