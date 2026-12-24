use std::os::unix::fs::symlink;

use super::{super::holders::tests::git, *};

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
    fn clear(&self) -> Vec<PathBuf> {
        self.clear_started(SystemTime::now() + Duration::from_secs(3600))
    }

    fn clear_started(&self, started: SystemTime) -> Vec<PathBuf> {
        let mut cleared = clear_on(
            &Computer {
                started,
                processes: &self.processes,
            },
            &self.root,
        );
        cleared.sort();
        cleared
    }

    fn process(&self, pid: u32, name: &str, cwd: &Path) -> PathBuf {
        let process = self.processes.join(pid.to_string());
        fs::create_dir_all(process.join("fd")).unwrap();
        fs::write(process.join("comm"), format!("{name}\n")).unwrap();
        symlink(cwd, process.join("cwd")).unwrap();
        process
    }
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

    assert_eq!(fixture.clear(), locks);
    assert!(locks.iter().all(|path| !path.exists()));
    assert!(kept.iter().all(|path| path.exists()));
    git(&fixture.root, &["config", "example.name", "value"]);
    fs::write(fixture.root.join("file"), "text").unwrap();
    git(&fixture.root, &["add", "file"]);
    git(&fixture.root, &["pack-refs", "--all"]);
    assert_eq!(fixture.clear(), Vec::<PathBuf>::new());
}

#[test]
fn a_lock_made_since_the_start_or_just_before_it_stays() {
    let fixture = Fixture::new();
    let lock = fixture.lock(fixture.common.join("index.lock"));
    let now = SystemTime::now();
    for started in [now - Duration::from_secs(3600), now, now + MARGIN / 2] {
        assert!(fixture.clear_started(started).is_empty());
    }
    // A program can set the time a file was written, but not when it changed.
    fs::File::open(&lock)
        .unwrap()
        .set_modified(SystemTime::UNIX_EPOCH)
        .unwrap();
    assert!(fixture.clear_started(now).is_empty());
    assert!(lock.exists());
    // The real clock says the same of a file made just now.
    clear(&fixture.root);
    assert!(lock.exists());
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
    for directory in [&fixture.root, &nested, &fixture.common] {
        let process = fixture.process(7, "git", directory);
        assert!(fixture.clear().is_empty(), "{}", directory.display());
        end(process);
    }
    // Git that cannot be placed.
    let process = fixture.process(7, "git-remote-http", &elsewhere);
    fs::remove_file(process.join("cwd")).unwrap();
    fs::write(process.join("cwd"), "").unwrap();
    assert!(fixture.clear().is_empty());
    end(process);
    // Another program with the lock open.
    let process = fixture.process(8, "editor", &elsewhere);
    symlink(&lock, process.join("fd/3")).unwrap();
    assert!(fixture.clear().is_empty());
    end(process);
    assert!(lock.exists());

    // Git at work in another repository, and a shell in this one.
    fixture.process(7, "git", &elsewhere);
    fixture.process(8, "fish", &fixture.root);
    assert_eq!(fixture.clear(), [lock]);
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

    assert!(fixture.clear().is_empty());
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
    assert!(fixture.clear().is_empty());
    assert!(lock.exists());
    drop(other);
    assert_eq!(fixture.clear(), [lock]);
}
