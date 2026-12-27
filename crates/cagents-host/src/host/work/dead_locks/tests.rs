use std::{
    os::unix::fs::symlink,
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
};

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

    fn empty_lock(&self, path: PathBuf) -> PathBuf {
        fs::write(&path, "").unwrap();
        path
    }

    fn computer(&self, started: SystemTime) -> Computer<'_> {
        Computer::real(started, &self.processes)
    }

    /// Every file here is from before a computer that starts in an hour.
    fn clear(&self) -> Outcome {
        self.clear_started(SystemTime::now() + Duration::from_secs(3600))
    }

    fn clear_started(&self, started: SystemTime) -> Outcome {
        self.clear_with(&self.computer(started))
    }

    fn clear_with(&self, computer: &Computer<'_>) -> Outcome {
        match clear_on(computer, &self.root) {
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

fn git_output(directory: &Path, arguments: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(directory)
        .args(["-c", "user.name=Test"])
        .args(["-c", "user.email=test@example.invalid"])
        .args(["-c", "commit.gpgsign=false"])
        .args(arguments)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .unwrap();
    assert!(output.status.success(), "git {arguments:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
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
    // A non-empty maintenance.lock and unrelated files are never removed.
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
fn empty_maintenance_lock_with_small_backlog_is_removed() {
    let fixture = Fixture::new();
    let maintenance = fixture.empty_lock(fixture.common.join(MAINTENANCE_LOCK));
    assert_eq!(fixture.clear(), Outcome::Removed(vec![maintenance.clone()]));
    assert!(!maintenance.exists());
}

#[test]
fn empty_maintenance_lock_with_large_backlog_packs_without_pruning_first() {
    let fixture = Fixture::new();
    // Create an unreachable commit from a deleted branch and drop reflogs so
    // a pruning gc would delete it; age loose objects past the 2-week window.
    git(&fixture.root, &["checkout", "-q", "-b", "lost"]);
    fs::write(fixture.root.join("lost.txt"), "keep this commit").unwrap();
    git(&fixture.root, &["add", "lost.txt"]);
    git(&fixture.root, &["commit", "-q", "-m", "Lost work"]);
    let lost_oid = git_output(&fixture.root, &["rev-parse", "HEAD"]);
    git(&fixture.root, &["checkout", "-q", "main"]);
    git(&fixture.root, &["branch", "-q", "-D", "lost"]);
    let _ = fs::remove_dir_all(fixture.common.join("logs"));
    let old = SystemTime::now() - Duration::from_secs(30 * 24 * 3_600);
    for bucket in 0u8..=u8::MAX {
        let dir = fixture.common.join("objects").join(format!("{bucket:02x}"));
        if let Ok(entries) = fs::read_dir(&dir) {
            for entry in entries.flatten() {
                if entry.file_type().is_ok_and(|kind| kind.is_file()) {
                    fs::File::open(entry.path())
                        .unwrap()
                        .set_modified(old)
                        .unwrap();
                }
            }
        }
    }

    let maintenance = fixture.empty_lock(fixture.common.join(MAINTENANCE_LOCK));
    assert!(has_large_loose_object_backlog(&fixture.common, 3));

    let mut computer = fixture.computer(SystemTime::now() + Duration::from_secs(3600));
    computer.backlog_threshold = 3;
    assert_eq!(
        fixture.clear_with(&computer),
        Outcome::Removed(vec![maintenance.clone()])
    );
    assert!(!maintenance.exists());
    // Loose objects were packed and the 30-day-old unreachable commit survived.
    assert!(!has_large_loose_object_backlog(&fixture.common, 1));
    assert_eq!(
        git_output(&fixture.root, &["cat-file", "-t", &lost_oid]),
        "commit"
    );
}

/// Git prunes at once where there are many packs, though hardly any object is
/// loose.
#[test]
fn a_dead_maintenance_lock_waits_for_a_pack_where_there_are_many_packs() {
    let fixture = Fixture::new();
    git(&fixture.root, &["repack", "-q", "-a", "-d"]);
    let maintenance = fixture.empty_lock(fixture.common.join(MAINTENANCE_LOCK));
    let mut computer = fixture.computer(SystemTime::now() + Duration::from_secs(3600));
    computer.pack_threshold = 1;
    let step = clear_step(&computer, &fixture.root);
    assert_eq!(step.outcome, NOTHING);
    assert!(step.maintenance.is_some());
    assert!(maintenance.exists());

    // Git counts no pack that is marked to be kept.
    for entry in fs::read_dir(fixture.common.join("objects/pack")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension() == Some(OsStr::new("pack")) {
            fs::write(path.with_extension("keep"), "").unwrap();
        }
    }
    let step = clear_step(&computer, &fixture.root);
    assert_eq!(step.outcome, Outcome::Removed(vec![maintenance]));
    assert!(step.maintenance.is_none());
}

#[test]
fn maintenance_lock_stays_while_packing_and_if_pack_fails_or_lock_changes() {
    let fixture = Fixture::new();
    let maintenance = fixture.empty_lock(fixture.common.join(MAINTENANCE_LOCK));
    let started = SystemTime::now() + Duration::from_secs(3600);
    let mut computer = fixture.computer(started);
    computer.backlog_threshold = 1;

    // Step 1: clear_step leaves maintenance.lock on disk while scheduling pack.
    let step = clear_step(&computer, &fixture.root);
    assert_eq!(step.outcome, NOTHING);
    let pending = step.maintenance.expect("large backlog schedules pack");
    assert!(
        maintenance.exists(),
        "maintenance.lock must stay until packing finishes"
    );

    // Failed pack keeps maintenance.lock in place.
    let saw_lock = AtomicBool::new(false);
    let failed = finish_maintenance(&computer, &pending, |_| {
        saw_lock.store(maintenance.exists(), Ordering::SeqCst);
        Err(io::Error::other("disk full"))
    });
    assert!(saw_lock.load(Ordering::SeqCst));
    assert_eq!(failed, MaintenanceOutcome::Kept);
    assert!(maintenance.exists());

    // Replacing maintenance.lock while packing prevents removal of the new file.
    // Create the replacement before renaming so the kernel assigns a distinct inode.
    let replaced = finish_maintenance(&computer, &pending, |_| {
        let replacement = fixture.common.join("objects/maintenance.lock.replacement");
        fs::write(&replacement, "").unwrap();
        fs::rename(&replacement, &maintenance).unwrap();
        Ok(())
    });
    assert_eq!(replaced, MaintenanceOutcome::Kept);
    assert!(maintenance.exists());

    // Unchanged maintenance.lock is removed once packing succeeds.
    let fresh_step = clear_step(&computer, &fixture.root);
    let fresh_pending = fresh_step.maintenance.expect("pending maintenance");
    assert_eq!(
        finish_maintenance(&computer, &fresh_pending, |_| Ok(())),
        MaintenanceOutcome::Removed
    );
    assert!(!maintenance.exists());
}

#[test]
fn a_lock_made_since_the_start_stays() {
    let fixture = Fixture::new();
    let lock = fixture.lock(fixture.common.join("index.lock"));
    let now = SystemTime::now();
    for started in [now - Duration::from_secs(3600), now] {
        assert_eq!(fixture.clear_started(started), NOTHING);
    }
    // Within the clock-skew margin stays.
    assert_eq!(fixture.clear_started(now + Duration::from_secs(1)), NOTHING);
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
    // Another program with the lock open directly.
    let process = fixture.process(8, "editor", &elsewhere);
    symlink(&lock, process.join("fd/3")).unwrap();
    assert_eq!(fixture.clear(), Outcome::Held(8));
    end(process);
    // Another program with the lock open through a symlinked path alias
    // (matched by device and inode even though the path string differs).
    let alias = elsewhere.join("alias-git");
    symlink(&fixture.common, &alias).unwrap();
    let process = fixture.process(11, "editor", &elsewhere);
    symlink(alias.join("config.lock"), process.join("fd/4")).unwrap();
    assert_eq!(fixture.clear(), Outcome::Held(11));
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
fn non_local_filesystem_keeps_all_locks_and_skips_pack() {
    let fixture = Fixture::new();
    let config = fixture.lock(fixture.common.join("config.lock"));
    let maintenance = fixture.empty_lock(fixture.common.join(MAINTENANCE_LOCK));
    let started = SystemTime::now() + Duration::from_secs(3600);
    let mut computer = fixture.computer(started);
    computer.local_disk = |_| Ok(false);
    computer.backlog_threshold = 1;

    let step = clear_step(&computer, &fixture.root);
    assert_eq!(step.outcome, NOTHING);
    assert!(step.maintenance.is_none());
    assert!(config.exists());
    assert!(maintenance.exists());

    // Filesystem probe errors also fail closed.
    computer.local_disk = |_| Err(io::Error::other("fstatfs unavailable"));
    let step = clear_step(&computer, &fixture.root);
    assert_eq!(step.outcome, NOTHING);
    assert!(step.maintenance.is_none());
    assert!(config.exists());
    assert!(maintenance.exists());
}

#[test]
fn local_filesystem_allowlist_rejects_network_and_fuse_filesystems() {
    for local in [
        libc::EXT4_SUPER_MAGIC as u64,
        libc::BTRFS_SUPER_MAGIC as u64,
        libc::XFS_SUPER_MAGIC as u64,
        libc::TMPFS_MAGIC as u64,
        0xF2F5_2010, // F2FS
        0x2FC1_2FC1, // ZFS
        0xCA45_1A4E, // bcachefs
    ] {
        assert!(is_local_filesystem_magic(local), "{local:#x}");
    }
    for non_local in [
        0x6969,      // NFS
        0x517B,      // SMB
        0xFF53_4D42, // CIFS
        0x6573_5546, // FUSE / sshfs
        0x0102_1997, // 9P
        0x00C3_6400, // Ceph
        0xDEAD_BEEF, // unknown
    ] {
        assert!(!is_local_filesystem_magic(non_local), "{non_local:#x}");
    }
}

#[test]
fn lock_replaced_right_before_unlink_is_preserved() {
    let fixture = Fixture::new();
    let lock = fixture.lock(fixture.common.join("config.lock"));
    let started = SystemTime::now() + Duration::from_secs(3600);
    let swap = |path: &Path| {
        let replacement = path.with_extension("lock.replacement");
        fs::write(&replacement, "fresh-writer").unwrap();
        fs::rename(&replacement, path).unwrap();
    };
    let mut computer = fixture.computer(started);
    computer.before_verify = Some(&swap);

    assert_eq!(fixture.clear_with(&computer), NOTHING);
    assert_eq!(fs::read_to_string(&lock).unwrap(), "fresh-writer");
}

#[test]
fn unreadable_process_table_keeps_locks() {
    let fixture = Fixture::new();
    let lock = fixture.lock(fixture.common.join("config.lock"));
    let missing_proc = fixture.directory.path().join("no-such-proc");
    let computer = Computer::real(SystemTime::now() + Duration::from_secs(3600), &missing_proc);

    assert_eq!(fixture.clear_with(&computer), NOTHING);
    assert!(lock.exists());
}

#[test]
fn only_an_ordinary_file_of_its_own_is_a_lock() {
    let fixture = Fixture::new();
    let target = fixture.lock(fixture.root.join("precious"));
    symlink(&target, fixture.common.join("config.lock")).unwrap();
    fs::hard_link(&target, fixture.common.join("index.lock")).unwrap();
    fs::create_dir(fixture.linked.join("index.lock")).unwrap();
    let empty_target = fixture.empty_lock(fixture.root.join("empty-precious"));
    symlink(&empty_target, fixture.common.join(MAINTENANCE_LOCK)).unwrap();
    // A linked directory of references is not looked through.
    let outside = fixture.directory.path().join("outside");
    fs::create_dir(&outside).unwrap();
    let beyond = fixture.lock(outside.join("branch.lock"));
    symlink(&outside, fixture.common.join("refs/heads/outside")).unwrap();

    assert_eq!(fixture.clear(), NOTHING);
    assert!(target.exists() && empty_target.exists() && beyond.exists());
    assert!(fixture.common.join("config.lock").is_symlink());
    assert!(fixture.common.join(MAINTENANCE_LOCK).is_symlink());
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
