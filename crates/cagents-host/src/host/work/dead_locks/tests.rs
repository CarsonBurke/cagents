use std::os::unix::fs::symlink;

use super::{super::holders::tests::git, *};

const NOTHING: Outcome = Outcome::Removed(Vec::new());

struct Fixture {
    directory: tempfile::TempDir,
    root: PathBuf,
    common: PathBuf,
    linked: PathBuf,
    processes: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let base = directory.path().canonicalize().unwrap();
        let root = base.join("project");
        let processes = base.join("proc");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&processes).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        git(
            &root,
            &["commit", "-q", "--allow-empty", "-m", "Begin the project"],
        );
        git(
            &root,
            &["worktree", "add", "-q", "-b", "feature", "../linked"],
        );
        Self {
            common: root.join(".git"),
            linked: root.join(".git/worktrees/linked"),
            root,
            processes,
            directory,
        }
    }

    fn lock(&self, path: PathBuf) -> PathBuf {
        fs::write(&path, "half").unwrap();
        path
    }

    /// Every file here is from before a computer that starts in an hour.
    fn clear(&self) -> Outcome {
        self.clear_started(SystemTime::now() + Duration::from_secs(3600))
    }

    fn clear_started(&self, started: SystemTime) -> Outcome {
        let computer = Computer {
            started,
            processes: &self.processes,
        };
        match clear_on(&computer, &self.root) {
            Outcome::Removed(mut removed) => {
                removed.sort();
                Outcome::Removed(removed)
            }
            held => held,
        }
    }

    fn process(&self, pid: u32, name: &str, cwd: &Path) -> PathBuf {
        let process = self.processes.join(pid.to_string());
        fs::create_dir_all(process.join("fd")).unwrap();
        fs::write(process.join("comm"), format!("{name}\n")).unwrap();
        symlink(cwd, process.join("cwd")).unwrap();
        process
    }
}

/// Projects are saved by their common directory, not by a checkout.
#[test]
fn a_project_is_found_by_its_common_directory() {
    let mut fixture = Fixture::new();
    fixture.root = fixture.common.clone();
    let head = fixture.lock(fixture.common.join("HEAD.lock"));
    assert_eq!(fixture.clear(), Outcome::Removed(vec![head]));
}

#[test]
fn locks_from_before_the_start_go_and_git_works_again() {
    let fixture = Fixture::new();
    let mut locks = [
        fixture.common.join("config.lock"),
        fixture.common.join("index.lock"),
        fixture.common.join("packed-refs.lock"),
        fixture.common.join("refs/heads/feature.lock"),
        fixture.linked.join("HEAD.lock"),
        fixture.linked.join("index.lock"),
    ]
    .map(|path| fixture.lock(path));
    locks.sort();
    // Neither a lock of these kinds nor anything Git waits for.
    let kept = [
        fixture.common.join("objects/maintenance.lock"),
        fixture.common.join("notes.lock"),
        fixture.root.join("Cargo.lock"),
        fixture.root.join("index.lock"),
    ]
    .map(|path| fixture.lock(path));

    assert_eq!(fixture.clear(), Outcome::Removed(locks.to_vec()));
    assert!(locks.iter().all(|path| !path.exists()));
    assert!(kept.iter().all(|path| path.exists()));
    git(&fixture.root, &["config", "example.name", "value"]);
    fs::write(fixture.root.join("file"), "text").unwrap();
    git(&fixture.root, &["add", "file"]);
    git(&fixture.root, &["pack-refs", "--all"]);
    assert_eq!(fixture.clear(), NOTHING);
}

#[test]
fn a_lock_made_since_the_start_stays() {
    let fixture = Fixture::new();
    let lock = fixture.lock(fixture.common.join("index.lock"));
    let now = SystemTime::now();
    for started in [now - Duration::from_secs(3600), now] {
        assert_eq!(fixture.clear_started(started), NOTHING);
    }
    // A program can set the time a file was written, but not when it changed.
    fs::File::open(&lock)
        .unwrap()
        .set_modified(SystemTime::UNIX_EPOCH)
        .unwrap();
    assert_eq!(fixture.clear_started(now), NOTHING);
    // The real clock says the same of a file made just now.
    let held = Held::default();
    held.clear(&fixture.root, true);
    assert!(lock.exists());
    assert!(held.kept.lock().unwrap().is_empty());
    // Power that failed is often back within seconds.
    let started = SystemTime::now() + Duration::from_secs(15);
    assert_eq!(
        fixture.clear_started(started),
        Outcome::Removed(vec![lock.clone()])
    );
}

#[test]
fn a_lock_that_a_process_may_hold_stays() {
    let fixture = Fixture::new();
    let elsewhere = fixture.directory.path().canonicalize().unwrap();
    let lock = fixture.lock(fixture.common.join("config.lock"));
    let end = |process: PathBuf| fs::remove_dir_all(process).unwrap();

    // Git waiting for an editor, in either checkout or in a folder of one.
    let nested = elsewhere.join("linked/deep/folder");
    fs::create_dir_all(&nested).unwrap();
    // A folder of no repository says that Git was told which one to use.
    for directory in [&fixture.root, &nested, &fixture.common, &PathBuf::from("/")] {
        let process = fixture.process(7, "git", directory);
        assert_eq!(fixture.clear(), Outcome::Held(7), "{}", directory.display());
        end(process);
    }
    // Git that cannot be placed.
    let process = fixture.process(7, "git-remote-http", &elsewhere);
    fs::remove_file(process.join("cwd")).unwrap();
    fs::write(process.join("cwd"), "").unwrap();
    assert_eq!(fixture.clear(), Outcome::Held(7));
    end(process);
    // Another program with the lock open.
    let process = fixture.process(8, "editor", &elsewhere);
    symlink(&lock, process.join("fd/3")).unwrap();
    assert_eq!(fixture.clear(), Outcome::Held(8));
    end(process);
    assert!(lock.exists());

    // Git at work in another repository, and a shell in this one.
    let other = elsewhere.join("other");
    fs::create_dir(&other).unwrap();
    git(&other, &["init", "-q"]);
    fixture.process(7, "git", &other);
    fixture.process(8, "fish", &fixture.root);
    // Neither works in a repository of its own accord.
    fixture.process(9, "gitui", Path::new("/"));
    fixture.process(10, "git-credential-", Path::new("/"));
    assert_eq!(fixture.clear(), Outcome::Removed(vec![lock]));
}

#[test]
fn only_an_ordinary_file_of_its_own_is_a_lock() {
    let fixture = Fixture::new();
    let target = fixture.lock(fixture.root.join("precious"));
    symlink(&target, fixture.common.join("config.lock")).unwrap();
    fs::hard_link(&target, fixture.common.join("index.lock")).unwrap();
    fs::create_dir(fixture.linked.join("index.lock")).unwrap();
    // A linked directory of references is not looked through.
    let outside = fixture.directory.path().join("outside");
    fs::create_dir(&outside).unwrap();
    let beyond = fixture.lock(outside.join("branch.lock"));
    symlink(&outside, fixture.common.join("refs/heads/outside")).unwrap();

    assert_eq!(fixture.clear(), NOTHING);
    assert!(target.exists() && beyond.exists());
    assert!(fixture.common.join("config.lock").is_symlink());
}

#[test]
fn a_lock_another_daemon_is_removing_is_left_to_it() {
    let fixture = Fixture::new();
    let lock = fixture.lock(fixture.common.join("config.lock"));
    let other = fs::File::open(&lock).unwrap();
    // SAFETY: the descriptor is open for the whole call.
    assert_eq!(
        unsafe { libc::flock(other.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    assert_eq!(fixture.clear(), NOTHING);
    assert!(lock.exists());
    // Unlocked by name, as a child another test starts may share the file.
    // SAFETY: the descriptor is open for the whole call.
    assert_eq!(unsafe { libc::flock(other.as_raw_fd(), libc::LOCK_UN) }, 0);
    assert_eq!(fixture.clear(), Outcome::Removed(vec![lock]));
}

#[test]
fn a_repository_whose_locks_were_kept_is_looked_at_again() {
    let fixture = Fixture::new();
    let held = Held::default();
    let known = |held: &Held| held.kept.lock().unwrap().contains_key(&fixture.root);
    held.clear(&fixture.root, false);
    assert!(!known(&held), "only a first look finds locks to keep");
    let long_ago = Instant::now().checked_sub(AGAIN).unwrap();
    held.kept
        .lock()
        .unwrap()
        .insert(fixture.root.clone(), long_ago);
    held.clear(&fixture.root, false);
    assert!(!known(&held), "nothing is left to come back for");
    held.kept
        .lock()
        .unwrap()
        .insert(fixture.root.clone(), Instant::now());
    held.clear(&fixture.root, false);
    assert!(known(&held), "not again so soon");
}

/// The app or the daemon was killed a moment ago, on a computer that runs on.
#[test]
fn locks_of_a_killed_cagents_go_at_any_scan_and_a_running_ones_stay() {
    let fixture = Fixture::new();
    let lock = |directory: &Path, name: &str| {
        let directory = Root::open(directory).unwrap();
        crate::repository::GitFileLock::acquire_beneath(&directory, OsStr::new(name)).unwrap()
    };
    let gits = fixture.lock(fixture.common.join("config.lock"));
    for first in [true, false] {
        lock(&fixture.common, "HEAD").leave_behind();
        lock(&fixture.common.join("refs/heads"), "feature").leave_behind();
        lock(&fixture.linked, "index").leave_behind();
        let running = lock(&fixture.linked, "HEAD");
        Held::default().clear(&fixture.root, first);
        running.check().unwrap();
        assert!(gits.exists());
        assert!(!fixture.common.join("HEAD.lock").exists());
        assert!(!fixture.common.join("refs/heads/feature.lock").exists());
        assert!(!fixture.linked.join("index.lock").exists());
    }
}
