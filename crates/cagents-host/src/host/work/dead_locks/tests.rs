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
        // Only the maintenance that a test asks for runs, and it is over by
        // then. Any other holds and removes the lock these tests put there.
        git(&root, &["config", "maintenance.auto", "false"]);
        git(&root, &["config", "maintenance.autoDetach", "false"]);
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

/// How a commit that nothing names any more is kept.
#[derive(Clone, Copy, Debug)]
enum Kept {
    Loose,
    /// In a pack, beside this many more.
    Packed(usize),
    Cruft,
}

/// A commit of a deleted branch, forty days old, in a repository that has the
/// lock of a maintenance that died.
fn lost_commit(kept: Kept) -> (Fixture, String, PathBuf) {
    let fixture = Fixture::new();
    let root = &fixture.root;
    git(root, &["checkout", "-q", "-b", "lost"]);
    fs::write(root.join("lost.txt"), "keep this commit").unwrap();
    git(root, &["add", "lost.txt"]);
    git(root, &["commit", "-q", "-m", "Lost work"]);
    let lost = git_output(root, &["rev-parse", "HEAD"]);
    let old = SystemTime::now() - Duration::from_secs(40 * 24 * 3_600);
    let age = || {
        let objects = fixture.common.join("objects");
        for directory in fs::read_dir(objects).unwrap().flatten() {
            for file in fs::read_dir(directory.path())
                .into_iter()
                .flatten()
                .flatten()
            {
                let file = fs::File::open(file.path()).unwrap();
                file.set_modified(old).unwrap();
            }
        }
    };
    if !matches!(kept, Kept::Loose) {
        git(root, &["repack", "-q", "-a", "-d"]);
    }
    git(root, &["checkout", "-q", "main"]);
    git(root, &["branch", "-q", "-D", "lost"]);
    fs::remove_dir_all(fixture.common.join("logs")).unwrap();
    age();
    match kept {
        Kept::Loose => {}
        Kept::Packed(more) => {
            for number in 0..more {
                let message = format!("Go on {number}");
                git(root, &["commit", "-q", "--allow-empty", "-m", &message]);
                git(root, &["repack", "-q", "-d"]);
            }
        }
        Kept::Cruft => git(root, &["repack", "-q", "-a", "-d", "--cruft"]),
    }
    age();
    let lock = fixture.empty_lock(fixture.common.join(MAINTENANCE_LOCK));
    (fixture, lost, lock)
}

fn has(fixture: &Fixture, commit: &str) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(&fixture.root)
        .args(["cat-file", "-e", commit])
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap()
        .success()
}

/// What Git's maintenance does once it finds the packs worth merging, and with
/// loose objects.
fn prune(fixture: &Fixture) {
    let expiry = "--cruft-expiration=2.weeks.ago";
    git(
        &fixture.root,
        &["repack", "-q", "-a", "-d", "--cruft", expiry],
    );
    git(&fixture.root, &["prune", "--expire=2.weeks.ago"]);
}

/// The first maintenance after the lock is gone deletes no commit that only a
/// lost branch held, however few packs or loose objects there are.
#[test]
fn a_lost_commit_outlives_the_maintenance_that_a_dead_lock_held_off() {
    for kept in [
        Kept::Loose,
        Kept::Packed(0),
        Kept::Packed(1),
        Kept::Packed(3),
        Kept::Packed(10),
        Kept::Cruft,
    ] {
        let (fixture, lost, lock) = lost_commit(kept);
        let outcome = fixture.clear();
        assert_eq!(outcome, Outcome::Removed(vec![lock.clone()]), "{kept:?}");
        assert!(!lock.exists());
        git(&fixture.root, &["maintenance", "run", "--auto", "--quiet"]);
        assert!(has(&fixture, &lost), "{kept:?}: first maintenance");
        prune(&fixture);
        assert!(has(&fixture, &lost), "{kept:?}: pruning");

        // Without the repack it is gone, so the above says something.
        let (fixture, lost, lock) = lost_commit(kept);
        fs::remove_file(lock).unwrap();
        prune(&fixture);
        assert!(!has(&fixture, &lost), "{kept:?}: nothing was packed");
    }
}

/// Git before 2.50 can succeed without packing what nothing names, and leave
/// it loose and as old as it was.
#[test]
fn a_repack_that_leaves_old_loose_objects_is_tried_again_and_then_keeps_the_lock() {
    let (fixture, lost, lock) = lost_commit(Kept::Loose);
    let computer = fixture.computer(SystemTime::now() + Duration::from_secs(3600));
    let objects = fixture.common.join("objects");
    let runs = std::cell::Cell::new(0);
    let finish = |packs_on: usize| {
        runs.set(0);
        let pending = pending(&computer, &fixture);
        finish_maintenance(&computer, &Packed::default(), &pending, |common| {
            pack_without_pruning(&computer, common, &CancellationToken::new(), |_, _| {
                runs.set(runs.get() + 1);
                if runs.get() == packs_on {
                    // As if they were in a pack now.
                    for first in 0..=u8::MAX {
                        let _ = fs::remove_dir_all(objects.join(format!("{first:02x}")));
                    }
                }
                Ok(())
            })
        })
    };
    assert_eq!(finish(3), MaintenanceOutcome::Kept);
    assert_eq!(runs.get(), 2);
    assert!(lock.exists() && has(&fixture, &lost));

    assert_eq!(finish(2), MaintenanceOutcome::Removed);
    assert_eq!(runs.get(), 2);
    assert!(!lock.exists());

    // One written meanwhile is new, and what a crash cut short is no object.
    fixture.empty_lock(lock.clone());
    let directory = objects.join("ab");
    fs::create_dir_all(&directory).unwrap();
    let write = |name: &str, at: SystemTime| {
        let file = fs::File::create(directory.join(name)).unwrap();
        file.set_modified(at).unwrap();
    };
    write("tmp_obj_cut", SystemTime::UNIX_EPOCH);
    write(&"c".repeat(38), SystemTime::now() + Duration::from_secs(60));
    assert_eq!(finish(3), MaintenanceOutcome::Removed);
    assert_eq!(runs.get(), 1);
}

/// Where every pack is marked to be kept, Git before 2.50 never packs what
/// nothing names. Its lock then stays; newer ones pack it.
#[test]
fn a_lost_commit_beside_a_kept_pack_is_never_pruned() {
    let (fixture, lost, lock) = lost_commit(Kept::Loose);
    git(&fixture.root, &["repack", "-q", "-d"]);
    let mut kept = 0;
    for file in fs::read_dir(fixture.common.join("objects/pack")).unwrap() {
        let path = file.unwrap().path();
        if path.extension() == Some(OsStr::new("pack")) {
            fs::write(path.with_extension("keep"), "").unwrap();
            kept += 1;
        }
    }
    assert_eq!(kept, 1);
    if fixture.clear() == NOTHING {
        assert!(lock.exists());
    } else {
        assert!(!lock.exists());
        prune(&fixture);
    }
    assert!(has(&fixture, &lost));
}

fn pending(computer: &Computer<'_>, fixture: &Fixture) -> PendingMaintenance {
    let step = clear_step(computer, &fixture.root);
    assert_eq!(step.outcome, NOTHING);
    step.maintenance.expect("a repack comes first")
}

/// A process that another thread is starting has a copy of every open file
/// until it runs its own program, which may be after a look at a lock is over.
#[test]
fn a_look_lets_go_of_a_lock_that_a_starting_process_has_a_copy_of() {
    let fixture = Fixture::new();
    let lock = fixture.empty_lock(fixture.common.join(MAINTENANCE_LOCK));
    let copies = std::cell::RefCell::new(Vec::new());
    let copy = |_: &Path, file: &fs::File| {
        copies.borrow_mut().push(file.try_clone().unwrap());
    };
    let mut computer = fixture.computer(SystemTime::now() + Duration::from_secs(3600));
    computer.before_verify = Some(&copy);

    let pending = pending(&computer, &fixture);
    assert_eq!(copies.borrow().len(), 1);
    let outcome = remove_packed(&computer, &pending);
    assert_eq!(outcome, MaintenanceOutcome::Removed);
    assert!(!lock.exists());
}

#[test]
fn maintenance_lock_stays_while_packing_and_if_pack_fails_or_lock_changes() {
    let fixture = Fixture::new();
    let maintenance = fixture.empty_lock(fixture.common.join(MAINTENANCE_LOCK));
    let computer = fixture.computer(SystemTime::now() + Duration::from_secs(3600));
    let packed = Packed::default();

    let first = pending(&computer, &fixture);
    assert!(maintenance.exists(), "it stays until packing finishes");

    // Failed pack keeps maintenance.lock in place.
    let saw_lock = AtomicBool::new(false);
    let failed = finish_maintenance(&computer, &packed, &first, |_| {
        saw_lock.store(maintenance.exists(), Ordering::SeqCst);
        Err(io::Error::other("disk full"))
    });
    assert!(saw_lock.load(Ordering::SeqCst));
    assert_eq!(failed, MaintenanceOutcome::Kept);
    assert!(maintenance.exists());

    // Replacing maintenance.lock while packing prevents removal of the new file.
    // Create the replacement before renaming so the kernel assigns a distinct inode.
    let packed = Packed::default();
    let replaced = finish_maintenance(&computer, &packed, &first, |_| {
        let replacement = fixture.common.join("objects/maintenance.lock.replacement");
        fs::write(&replacement, "").unwrap();
        fs::rename(&replacement, &maintenance).unwrap();
        Ok(())
    });
    assert_eq!(replaced, MaintenanceOutcome::Kept);
    assert!(maintenance.exists());

    // Unchanged maintenance.lock is removed once packing succeeds.
    let fresh = pending(&computer, &fixture);
    assert_eq!(
        finish_maintenance(&computer, &packed, &fresh, |_| Ok(())),
        MaintenanceOutcome::Removed
    );
    assert!(!maintenance.exists());
}

/// A busy repository isn't packed again each time a process is in the way.
#[test]
fn a_repository_packed_for_its_lock_only_waits_for_the_process() {
    let fixture = Fixture::new();
    let lock = fixture.empty_lock(fixture.common.join(MAINTENANCE_LOCK));
    let computer = fixture.computer(SystemTime::now() + Duration::from_secs(3600));
    let packed = Packed::default();
    let first = pending(&computer, &fixture);
    let packs = std::cell::Cell::new(0);
    let finish = |pending: &PendingMaintenance| {
        finish_maintenance(&computer, &packed, pending, |_| {
            packs.set(packs.get() + 1);
            Ok(())
        })
    };
    let process = fixture.process(7, "git", &fixture.root);
    for _ in 0..2 {
        assert_eq!(finish(&first), MaintenanceOutcome::Held(7));
        assert_eq!(packs.get(), 1);
    }

    // What was packed days ago is old again before long, and another lock says
    // nothing about when this repository was packed.
    let long_ago = SystemTime::now() - PACKED_FOR;
    packed.entries().get_mut(&first.common).unwrap().at = long_ago;
    assert_eq!(finish(&first), MaintenanceOutcome::Held(7));
    assert_eq!(packs.get(), 2);
    let other = fixture.common.join("objects/other");
    fs::write(&other, "").unwrap();
    fs::rename(&other, &lock).unwrap();
    fs::remove_dir_all(&process).unwrap();
    let second = pending(&computer, &fixture);
    fixture.process(7, "git", &fixture.root);
    assert_eq!(finish(&second), MaintenanceOutcome::Held(7));
    assert_eq!(packs.get(), 3);

    fs::remove_dir_all(&process).unwrap();
    assert_eq!(finish(&second), MaintenanceOutcome::Removed);
    assert_eq!(packs.get(), 3);
    assert!(!lock.exists());
    assert!(packed.entries().is_empty());
}

/// The first scan of a project is repeated within seconds until one succeeds.
#[test]
fn a_repository_that_could_not_be_packed_is_left_alone_for_a_day() {
    let fixture = Fixture::new();
    let lock = fixture.empty_lock(fixture.common.join(MAINTENANCE_LOCK));
    let computer = fixture.computer(SystemTime::now() + Duration::from_secs(3600));
    let packed = Packed::default();
    let first = pending(&computer, &fixture);
    let packs = std::cell::Cell::new(0);
    let finish = |pending: &PendingMaintenance, works: bool| {
        finish_maintenance(&computer, &packed, pending, |_| {
            packs.set(packs.get() + 1);
            let missing = || io::Error::other("a branch names a missing object");
            works.then_some(()).ok_or_else(missing)
        })
    };
    for _ in 0..3 {
        assert_eq!(finish(&first, false), MaintenanceOutcome::Kept);
        assert_eq!(packs.get(), 1);
    }
    let long_ago = SystemTime::now() - PACKED_FOR;
    packed.entries().get_mut(&first.common).unwrap().at = long_ago;
    assert_eq!(finish(&first, false), MaintenanceOutcome::Kept);
    assert_eq!(packs.get(), 2);

    // Another lock is another matter.
    let other = fixture.common.join("objects/other");
    fs::write(&other, "").unwrap();
    fs::rename(&other, &lock).unwrap();
    let second = pending(&computer, &fixture);
    assert_eq!(finish(&second, true), MaintenanceOutcome::Removed);
    assert_eq!(packs.get(), 3);
    assert!(!lock.exists());
}

/// Until something calls for a new look, no later scan would make one.
#[test]
fn a_repository_that_could_not_be_packed_is_looked_at_again() {
    let fixture = Fixture::new();
    let lock = fixture.empty_lock(fixture.common.join(MAINTENANCE_LOCK));
    let alternates = fixture.common.join("objects/info/alternates");
    fs::create_dir_all(alternates.parent().unwrap()).unwrap();
    fs::write(&alternates, "/another/repository/objects\n").unwrap();
    let started = SystemTime::now() + Duration::from_secs(3600);
    let held = Held::default();
    let scan = || {
        held.clear_older(&fixture.root, started, &fixture.processes);
        held.stop();
        assert!(!held.is_due(&fixture.root), "not again so soon");
    };
    let come_back = || {
        let mut kept = held.kept.lock().unwrap();
        let due = kept.get_mut(&fixture.root).expect("it is remembered");
        // A look before that would find the lock and leave it.
        let left = due.saturating_sub(since_boot());
        assert!(left > PACKED_FOR - AGAIN && left <= PACKED_FOR, "{left:?}");
        *due = since_boot();
        drop(kept);
        assert!(held.is_due(&fixture.root));
    };
    scan();
    come_back();

    // It would work now, but was tried within the day.
    fs::remove_file(&alternates).unwrap();
    scan();
    assert!(lock.exists());
    come_back();

    let long_ago = SystemTime::now() - PACKED_FOR;
    for attempt in held.packed.entries().values_mut() {
        attempt.at = long_ago;
    }
    scan();
    assert!(!lock.exists());
    assert!(held.kept.lock().unwrap().is_empty());
}

/// Each of these can be over a moment later, and the lock would stay for good.
#[test]
fn a_maintenance_lock_that_is_kept_is_looked_at_again() {
    let fixture = Fixture::new();
    let lock = fixture.empty_lock(fixture.common.join(MAINTENANCE_LOCK));
    let started = SystemTime::now() + Duration::from_secs(3600);
    let held = Held::default();
    let scan = |processes: &Path| {
        held.kept.lock().unwrap().clear();
        held.clear_older(&fixture.root, started, processes);
        held.stop();
        let kept = held.kept.lock().unwrap();
        kept.get(&fixture.root)
            .map(|due| due.saturating_sub(since_boot()) <= AGAIN)
    };

    assert_eq!(scan(&fixture.directory.path().join("no-proc")), Some(true));

    let other = fs::File::open(&lock).unwrap();
    // SAFETY: the descriptor is open for the whole call.
    let flock = |how| unsafe { libc::flock(other.as_raw_fd(), how) };
    assert_eq!(flock(libc::LOCK_EX | libc::LOCK_NB), 0);
    assert_eq!(scan(&fixture.processes), Some(true));
    assert_eq!(flock(libc::LOCK_UN), 0);

    let packs = fixture.common.canonicalize().unwrap();
    held.repacking.lock().unwrap().insert(packs.clone());
    assert_eq!(scan(&fixture.processes), Some(true));
    held.repacking.lock().unwrap().remove(&packs);
    assert!(lock.exists());

    assert_eq!(scan(&fixture.processes), None);
    assert!(!lock.exists());
}

/// Git may hold a lock with nothing open and work from another directory, so
/// that only its time tells that it is in use.
#[test]
fn a_clock_set_ahead_between_two_looks_makes_no_lock_older() {
    let fixture = Fixture::new();
    let started = SystemTime::now() - Duration::from_secs(3600);
    let held = Held::default();
    held.clear_older(&fixture.root, started, &fixture.processes);

    let locks = [
        fixture.lock(fixture.common.join("index.lock")),
        fixture.empty_lock(fixture.common.join(MAINTENANCE_LOCK)),
    ];
    let later = SystemTime::now() + Duration::from_secs(3600);
    held.clear_older(&fixture.root, later, &fixture.processes);
    held.stop();
    assert!(locks.iter().all(|lock| lock.exists()));

    // Whoever looks for the first time has only the clock to go by.
    let fresh = Held::default();
    fresh.clear_older(&fixture.root, later, &fixture.processes);
    fresh.stop();
    assert!(!locks.iter().any(|lock| lock.exists()));
}

/// The clock may be set back and right again before the next look for locks.
#[test]
fn a_scan_that_looks_for_nothing_still_reckons_the_start() {
    let fixture = Fixture::new();
    let held = Held::default();
    let later = SystemTime::now() + Duration::from_secs(3600);
    *held.started.lock().unwrap() = Some(later);
    held.clear(&fixture.root, false);
    let reckoned = held.started.lock().unwrap().unwrap();
    assert!(reckoned < SystemTime::now(), "{reckoned:?}");
}

/// Network time corrects the clock of a computer that started without knowing
/// the time, and what was packed until then looks weeks old.
#[test]
fn a_clock_set_while_packing_keeps_the_lock() {
    const HOUR: Duration = Duration::from_secs(3_600);
    let fixture = Fixture::new();
    let lock = fixture.empty_lock(fixture.common.join(MAINTENANCE_LOCK));
    let clocks = std::cell::Cell::new(Clocks {
        wall: SystemTime::now(),
        since_boot: HOUR,
    });
    let read = || Ok(clocks.get());
    let computer = Computer {
        clocks: &read,
        ..fixture.computer(SystemTime::now() + HOUR)
    };
    let pending = pending(&computer, &fixture);
    let finish = |change: fn(&mut Clocks)| {
        finish_maintenance(&computer, &Packed::default(), &pending, |_| {
            let mut now = clocks.get();
            change(&mut now);
            clocks.set(now);
            Ok(())
        })
    };
    let ahead = finish(|now| {
        now.wall += 25 * HOUR;
        now.since_boot += HOUR / 2;
    });
    assert_eq!(ahead, MaintenanceOutcome::Kept);
    let back = finish(|now| now.wall -= 25 * HOUR);
    assert_eq!(back, MaintenanceOutcome::Kept);
    assert!(lock.exists());

    // Packing may take days, and the clock be a little off.
    let slow = finish(|now| {
        now.wall += 73 * HOUR;
        now.since_boot += 72 * HOUR;
    });
    assert_eq!(slow, MaintenanceOutcome::Removed);
    assert!(!lock.exists());
}

/// Packing one deletes its own copy of what the other has too, which the other
/// may prune.
#[test]
fn a_repository_that_borrows_objects_is_not_packed() {
    let fixture = Fixture::new();
    let root = &fixture.root;
    git(root, &["commit", "-q", "--allow-empty", "-m", "Shared"]);
    git(root, &["repack", "-q", "-a", "-d"]);
    let lender = fixture.directory.path().join("lender");
    git(
        root,
        &["clone", "-q", "--bare", ".", lender.to_str().unwrap()],
    );
    let packs = || {
        let mut names = fs::read_dir(fixture.common.join("objects/pack"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        names.sort();
        names
    };
    let own = packs();
    assert!(!own.is_empty());
    let alternates = fixture.common.join("objects/info/alternates");
    fs::create_dir_all(alternates.parent().unwrap()).unwrap();
    let lent = format!("{}\n", lender.join("objects").display());
    fs::write(&alternates, lent).unwrap();
    let lock = fixture.empty_lock(fixture.common.join(MAINTENANCE_LOCK));
    assert_eq!(fixture.clear(), NOTHING);
    assert!(lock.exists());
    assert_eq!(packs(), own);

    // One that cannot be read as a file may name something too.
    fs::remove_file(&alternates).unwrap();
    fs::create_dir(&alternates).unwrap();
    assert_eq!(fixture.clear(), NOTHING);
    assert!(lock.exists());

    fs::remove_dir(&alternates).unwrap();
    fs::write(&alternates, "").unwrap();
    assert_eq!(fixture.clear(), Outcome::Removed(vec![lock]));
}

/// Packing writes everything a second time.
#[test]
fn a_repository_the_disk_has_no_room_to_pack_keeps_its_lock() {
    let fixture = Fixture::new();
    let lock = fixture.empty_lock(fixture.common.join(MAINTENANCE_LOCK));
    let mut computer = fixture.computer(SystemTime::now() + Duration::from_secs(3600));
    let pack = |computer: &Computer<'_>, repacks: &AtomicBool| {
        pack_without_pruning(
            computer,
            &fixture.common,
            &CancellationToken::new(),
            |common, cancellation| {
                repacks.store(true, Ordering::SeqCst);
                repack(common, cancellation)
            },
        )
    };
    let repacks = AtomicBool::new(false);
    // The reserve alone doesn't hold the objects as well.
    computer.free_space = |_| Ok(RESERVE);
    let error = pack(&computer, &repacks).unwrap_err();
    assert!(error.to_string().contains("too little room"), "{error}");
    computer.free_space = |_| Err(io::Error::other("statvfs unavailable"));
    pack(&computer, &repacks).unwrap_err();
    assert!(!repacks.load(Ordering::SeqCst));
    assert_eq!(fixture.clear_with(&computer), NOTHING);
    assert!(lock.exists());

    computer.free_space = |_| Ok(2 * RESERVE);
    pack(&computer, &repacks).unwrap();
    assert!(repacks.load(Ordering::SeqCst));

    // What is behind a link can be on another disk.
    symlink(&fixture.root, fixture.common.join("objects/elsewhere")).unwrap();
    pack(&computer, &repacks).unwrap_err();
}

/// A full disk must not stay full of what the failed repack wrote, and nothing
/// that something else is writing is touched.
#[test]
fn a_failed_repack_leaves_nothing_of_its_own() {
    let fixture = Fixture::new();
    let computer = fixture.computer(SystemTime::now() + Duration::from_secs(3600));
    let packs = fixture.common.join("objects/pack");
    let make = |names: &[&str]| {
        names
            .iter()
            .map(|name| packs.join(name))
            .collect::<Vec<_>>()
    };
    let earlier = make(&["tmp_pack_earlier", ".tmp-1-pack-earlier.idx"]);
    let own = make(&["tmp_pack_own", "tmp_idx_own", ".tmp-2-pack-own.pack"]);
    let whole = make(&["pack-new.pack", "pack-new.keep"]);
    let write = |paths: &[PathBuf]| paths.iter().for_each(|path| fs::write(path, "x").unwrap());
    write(&earlier);
    let fail = || {
        pack_without_pruning(
            &computer,
            &fixture.common,
            &CancellationToken::new(),
            |_, _| {
                write(&own);
                write(&whole);
                Err(io::Error::other("disk full"))
            },
        )
        .unwrap_err()
    };
    let all = |paths: &[PathBuf]| paths.iter().all(|path| path.exists());

    // Another program has one of them open, or a fetch may be writing them.
    let editor = fixture.process(8, "editor", Path::new("/"));
    symlink(&own[0], editor.join("fd/3")).unwrap();
    assert_eq!(fail().to_string(), "disk full");
    assert!(all(&own));
    fs::remove_dir_all(editor).unwrap();
    own.iter().for_each(|path| fs::remove_file(path).unwrap());
    let fetch = fixture.process(7, "git", &fixture.root);
    fail();
    assert!(all(&own));
    fs::remove_dir_all(fetch).unwrap();
    own.iter().for_each(|path| fs::remove_file(path).unwrap());

    fail();
    assert!(own.iter().all(|path| !path.exists()));
    assert!(all(&earlier) && all(&whole));
}

/// The daemon stops while Git writes a pack.
#[test]
fn a_cancelled_repack_keeps_the_lock_and_leaves_nothing() {
    let fixture = Fixture::new();
    let lock = fixture.empty_lock(fixture.common.join(MAINTENANCE_LOCK));
    let computer = fixture.computer(SystemTime::now() + Duration::from_secs(3600));
    let pending = pending(&computer, &fixture);
    let cancellation = CancellationToken::new();
    let partial = fixture.common.join("objects/pack/tmp_pack_cut");
    let outcome = finish_maintenance(&computer, &Packed::default(), &pending, |common| {
        pack_without_pruning(&computer, common, &cancellation, |common, cancellation| {
            fs::write(&partial, "x").unwrap();
            cancellation.cancel();
            repack(common, cancellation)
        })
    });
    assert_eq!(outcome, MaintenanceOutcome::Kept);
    assert!(lock.exists() && !partial.exists());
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

    let step = clear_step(&computer, &fixture.root);
    assert_eq!(step.outcome, NOTHING);
    assert!(step.maintenance.is_none());
    assert!(!step.maintenance_kept, "no later look can remove it");
    assert!(config.exists());
    assert!(maintenance.exists());

    // Filesystem probe errors also fail closed.
    computer.local_disk = |_| Err(io::Error::other("fstatfs unavailable"));
    let step = clear_step(&computer, &fixture.root);
    assert_eq!(step.outcome, NOTHING);
    assert!(step.maintenance.is_none());
    assert!(step.maintenance_kept, "the next look may tell");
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
    let swap = |path: &Path, _: &fs::File| {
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
    held.kept
        .lock()
        .unwrap()
        .insert(fixture.root.clone(), since_boot());
    held.clear(&fixture.root, false);
    assert!(!known(&held), "nothing is left to come back for");
    held.kept
        .lock()
        .unwrap()
        .insert(fixture.root.clone(), since_boot() + AGAIN);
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
