use super::{
    missing::{Taken, carry, carry_back},
    *,
};
use crate::worktree_cleanup::{
    FencedTarget, Progress, WRITTEN_MEANWHILE, progress::HIDDEN, remove_fenced_checkout,
    tests::fixture_git, underway,
};

struct Fixture {
    repository: PathBuf,
    common: PathBuf,
    worktree: PathBuf,
}

impl Fixture {
    /// A repository whose worktree `linked` has a changed, a new and an
    /// ignored file.
    fn new() -> Self {
        let root = crate::repository::retained_managed_fixture_directory();
        let repository = root.path().canonicalize().unwrap();
        let fixture = Self {
            common: repository.join(".git"),
            worktree: repository.join("linked"),
            repository,
        };
        fixture.git(&["init", "-b", "main"]);
        fs::write(fixture.repository.join("notes.txt"), "old").unwrap();
        fs::write(fixture.repository.join(".gitignore"), "/linked/\n/kept/\n").unwrap();
        fixture.git(&["add", "."]);
        fixture.git(&[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "-m",
            "initial",
        ]);
        fixture.git(&["worktree", "add", "-b", "feature", "linked"]);
        fs::write(fixture.worktree.join("notes.txt"), "new").unwrap();
        fs::create_dir(fixture.worktree.join("kept")).unwrap();
        fs::write(fixture.worktree.join("kept/ignored.txt"), "mine").unwrap();
        fixture
    }

    fn git(&self, arguments: &[&str]) -> String {
        let output = fixture_git(&self.repository)
            .args(arguments)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn remove(&self, left: impl FnOnce(&Path) -> Result<(), String>) -> Result<(), String> {
        let target =
            FencedTarget::capture(&self.repository, &self.worktree, Some("feature".into()))?;
        let service = crate::repository::RepositoryService::system("git");
        remove_fenced_checkout(target, || survey(&self.worktree), left, true, &service).map(drop)
    }

    /// Stops as a killed daemon does, holding Git's locks, `after` some steps.
    fn interrupted(&self, after: impl FnOnce(&mut Removal)) -> PathBuf {
        let checkout = Root::open(&self.worktree).unwrap();
        let admin = Root::open(&self.common.join("worktrees/linked")).unwrap();
        let mut head = GitFileLock::acquire(&admin.path().join("HEAD")).unwrap();
        let mut branch = GitFileLock::acquire(&self.common.join("refs/heads/feature")).unwrap();
        let mut removal =
            Removal::begin(&self.common, &checkout, &admin, &[&head, &branch]).unwrap();
        after(&mut removal);
        removal.keep = true;
        head.active = false;
        branch.active = false;
        removal.aside()
    }

    fn missing(&self) -> MissingRecord {
        MissingRecord::find(&self.common, &self.worktree).unwrap()
    }

    /// Takes Git's record of the worktree away, and stops there as a killed
    /// daemon does, `after` some steps. Returns where the record is.
    fn taken(&self, after: impl FnOnce(&mut Taken)) -> PathBuf {
        let record = self.missing();
        let mut taken = Taken::begin(&record).unwrap();
        carry(record.admin(), &taken.stored()).unwrap();
        taken.keep = true;
        after(&mut taken);
        taken.stored()
    }

    /// Records that a worktree is about to be made at `made`.
    fn attempt(&self, made: &Path) -> Removal {
        let record = Record {
            version: VERSION,
            being_made: true,
            path: made.as_os_str().as_bytes().to_vec(),
            admin: Vec::new(),
            made: Made { inode: 0, at: None },
            locks: Vec::new(),
            within: None,
        };
        let mut removal = Removal::write(&self.common, made, record, UNCHECKED).unwrap();
        removal.keep = true;
        removal
    }

    /// Has Git make the worktree `made` for an attempt that locks it so.
    fn make(&self, lock: &str) {
        self.make_at("made", lock);
    }

    fn make_at(&self, made: &str, lock: &str) {
        self.git(&[
            "worktree",
            "add",
            "--detach",
            "--no-checkout",
            "--lock",
            "--reason",
            lock,
            made,
            "main",
        ]);
    }

    /// Makes a directory that stands for a disk of its own.
    fn disk(&self) -> PathBuf {
        let disk = self.repository.join("disk");
        fs::create_dir(&disk).unwrap();
        disk
    }

    /// Runs `test` while only what the disk is mounted on is there.
    fn while_away(&self, disk: &Path, test: impl FnOnce()) {
        let elsewhere = self.common.join("elsewhere");
        fs::rename(disk, &elsewhere).unwrap();
        fs::create_dir(disk).unwrap();
        test();
        fs::remove_dir(disk).unwrap();
        fs::rename(&elsewhere, disk).unwrap();
    }

    /// Ends what a stopped daemon left, and waits until its files are gone.
    fn recover(&self) {
        recover(&self.common);
        let deadline = Instant::now() + Duration::from_secs(30);
        while !self.settled() {
            assert!(Instant::now() < deadline, "something is left");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn assert_whole(&self) {
        let read = |name: &str| fs::read_to_string(self.worktree.join(name)).unwrap();
        assert_eq!(
            (read("notes.txt"), read("kept/ignored.txt")),
            ("new".into(), "mine".into())
        );
        let worktree = self.worktree.to_str().unwrap();
        assert_eq!(
            self.git(&["-C", worktree, "status", "--porcelain"]),
            " M notes.txt\n"
        );
        // Neither lock is in the way of a commit.
        self.git(&["-C", worktree, "update-ref", "HEAD", "HEAD"]);
        assert!(!self.common.join("worktrees/linked/locked").exists());
        assert!(self.settled());
    }

    fn settled(&self) -> bool {
        let empty = |path: &Path, hidden: bool| {
            fs::read_dir(path)
                .unwrap()
                .flatten()
                .all(|entry| hidden && !entry.file_name().to_string_lossy().starts_with(HIDDEN))
        };
        empty(&records(&self.common), false) && empty(&self.repository, true)
    }

    /// Waits until the files of the removed worktree are gone, and checks that
    /// one on the branch `later` is in its place.
    fn assert_later_stays(&self) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !self.settled() {
            assert!(Instant::now() < deadline, "the files are still there");
            std::thread::sleep(Duration::from_millis(10));
        }
        let worktree = self.worktree.to_str().unwrap();
        assert_eq!(
            self.git(&["-C", worktree, "status", "--porcelain", "--branch"]),
            "## later\n"
        );
        assert_eq!(
            fs::read_to_string(self.worktree.join("notes.txt")).unwrap(),
            "old"
        );
        self.git(&["branch", "-D", "feature"]);
    }

    fn assert_gone(&self) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !self.settled() {
            assert!(Instant::now() < deadline, "the files are still there");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!self.git(&["worktree", "list"]).contains("linked"));
        // Its branch is no longer checked out, or locked.
        self.git(&["branch", "-D", "feature"]);
    }
}

macro_rules! isolated {
    ($name:literal) => {
        let Some(_git) = crate::repository::isolated_git_test(concat!(module_path!(), "::", $name))
        else {
            return;
        };
    };
}

#[test]
fn a_removed_folder_is_gone_at_once_and_its_files_soon_after() {
    isolated!("a_removed_folder_is_gone_at_once_and_its_files_soon_after");
    let fixture = Fixture::new();
    // Its own user may not change what is in it, as in a Go module cache.
    let forbidden = fixture.worktree.join("kept/forbidden");
    fs::create_dir(&forbidden).unwrap();
    fs::write(forbidden.join("file"), "").unwrap();
    fs::set_permissions(&forbidden, fs::Permissions::from_mode(0o500)).unwrap();
    fixture
        .remove(|aside| {
            assert!(!fixture.worktree.exists() && aside.join("notes.txt").exists());
            Ok(())
        })
        .unwrap();
    assert!(!fixture.worktree.exists());
    fixture.assert_gone();
}

#[test]
fn a_write_after_the_check_puts_the_worktree_back() {
    isolated!("a_write_after_the_check_puts_the_worktree_back");
    let fixture = Fixture::new();
    let refusal = fixture.remove(|aside| {
        fs::write(aside.join("kept/ignored.txt"), "else").unwrap();
        Ok(())
    });
    assert_eq!(refusal, Err(WRITTEN_MEANWHILE.into()));
    let ignored = fixture.worktree.join("kept/ignored.txt");
    assert_eq!(fs::read_to_string(&ignored).unwrap(), "else");
    fs::write(&ignored, "mine").unwrap();
    fixture.assert_whole();
    assert_eq!(
        fixture.remove(|_| Err("in use".into())),
        Err("in use".into())
    );
    fixture.assert_whole();
}

#[test]
fn an_interrupted_removal_is_undone_until_it_was_decided() {
    isolated!("an_interrupted_removal_is_undone_until_it_was_decided");
    let fixture = Fixture::new();
    for moved in [false, true] {
        let aside = fixture.interrupted(|removal| {
            if moved {
                removal.set_aside().unwrap();
            }
        });
        assert_eq!((aside.exists(), fixture.worktree.exists()), (moved, !moved));
        // Git doesn't take it for a worktree that is gone.
        fixture.git(&["worktree", "prune", "--expire", "now"]);
        // Projects are saved by their common directory.
        recover(if moved {
            &fixture.common
        } else {
            &fixture.repository
        });
        fixture.assert_whole();
    }
    fixture.interrupted(|removal| {
        removal.set_aside().unwrap();
        removal.decide().unwrap();
    });
    recover(&fixture.common);
    fixture.assert_gone();
}

#[test]
fn a_decided_removal_never_takes_what_came_after_it() {
    isolated!("a_decided_removal_never_takes_what_came_after_it");
    let fixture = Fixture::new();
    fixture.interrupted(|removal| {
        removal.set_aside().unwrap();
        removal.decide().unwrap();
    });
    fs::create_dir(&fixture.worktree).unwrap();
    fs::write(fixture.worktree.join("later.txt"), "later").unwrap();
    recover(&fixture.repository);
    let deadline = Instant::now() + Duration::from_secs(30);
    while !fixture.settled() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        fs::read_to_string(fixture.worktree.join("later.txt")).unwrap(),
        "later"
    );
}

/// Its Git directory gets the name that the one which goes had.
#[test]
fn a_worktree_made_there_during_a_removal_stays() {
    isolated!("a_worktree_made_there_during_a_removal_stays");
    let fixture = Fixture::new();
    fixture
        .remove(|_| {
            let refused = fixture_git(&fixture.repository)
                .args(["worktree", "add", "--force", "-b", "refused", "linked"])
                .output()
                .unwrap();
            assert!(!refused.status.success(), "it is locked until it is gone");
            // Told twice, Git replaces even a locked worktree.
            fixture.git(&[
                "worktree", "add", "--force", "--force", "-b", "later", "linked",
            ]);
            Ok(())
        })
        .unwrap();
    fixture.assert_later_stays();
}

#[test]
fn a_worktree_made_there_after_a_removal_was_cut_short_stays() {
    isolated!("a_worktree_made_there_after_a_removal_was_cut_short_stays");
    let fixture = Fixture::new();
    let mut stored = PathBuf::new();
    fixture.interrupted(|removal| {
        removal.set_aside().unwrap();
        removal.decide().unwrap();
        assert!(removal.retire().unwrap());
        stored = removal.stored_admin();
    });
    assert!(stored.join("index").exists());
    fixture.git(&["worktree", "add", "-b", "later", "linked"]);
    recover(&fixture.repository);
    fixture.assert_later_stays();
    assert!(!stored.exists());
}

/// An older daemon unlocked the worktree before it had Git remove its record.
#[test]
fn a_removal_an_older_daemon_decided_is_ended() {
    isolated!("a_removal_an_older_daemon_decided_is_ended");
    let fixture = Fixture::new();
    fixture.interrupted(|removal| {
        removal.set_aside().unwrap();
        removal.decide().unwrap();
        removal.let_go().unwrap();
    });
    recover(&fixture.repository);
    fixture.assert_gone();
}

/// Unlocked by a person, it is theirs to keep locked.
#[test]
fn a_decided_removal_waits_while_someone_else_locks_the_worktree() {
    isolated!("a_decided_removal_waits_while_someone_else_locks_the_worktree");
    let fixture = Fixture::new();
    let aside = fixture.interrupted(|removal| {
        removal.set_aside().unwrap();
        removal.decide().unwrap();
    });
    fixture.git(&["worktree", "unlock", "linked"]);
    fixture.git(&["worktree", "lock", "--reason", "mine", "linked"]);
    recover_now(&fixture.repository);
    let admin = fixture.common.join("worktrees/linked");
    assert_eq!(
        fs::read_to_string(admin.join("locked")).unwrap().trim_end(),
        "mine"
    );
    assert!(admin.join("index").exists() && aside.join("notes.txt").exists());

    fixture.git(&["worktree", "unlock", "linked"]);
    recover_now(&fixture.repository);
    fixture.assert_gone();
}

/// An older daemon doesn't know of Git's directory beside the record it ends.
#[test]
fn what_an_older_daemon_leaves_of_a_removal_goes_unless_it_is_anothers() {
    isolated!("what_an_older_daemon_leaves_of_a_removal_goes_unless_it_is_anothers");
    let fixture = Fixture::new();
    let mut paths = None;
    let aside = fixture.interrupted(|removal| {
        removal.set_aside().unwrap();
        removal.decide().unwrap();
        assert!(removal.retire().unwrap());
        let record = records(&fixture.common).join(removal.id.to_string());
        paths = Some((removal.stored_admin(), record));
    });
    let (stored, record) = paths.unwrap();
    fs::remove_dir_all(aside).unwrap();
    let written = fs::read(&record).unwrap();
    for ended in [&record, &fixture.common.join("refs/heads/feature.lock")] {
        fs::remove_file(ended).unwrap();
    }

    let lock = fs::read(stored.join("locked")).unwrap();
    for other in [None, Some("mine\n")] {
        fs::remove_file(stored.join("locked")).unwrap();
        if let Some(other) = other {
            fs::write(stored.join("locked"), other).unwrap();
        }
        recover_now(&fixture.repository);
        assert!(stored.join("HEAD").exists(), "{other:?}");
        fs::write(stored.join("locked"), &lock).unwrap();
    }
    // While its record or a note is there, that says what becomes of it.
    let id = record.file_name().unwrap().to_str().unwrap();
    let note = record.with_file_name(format!("{id}{}", missing::NOTE));
    for name in [&record, &note] {
        fs::write(name, &written).unwrap();
        clear_unrecorded(&fixture.common, id.parse().unwrap()).unwrap();
        assert!(stored.join("HEAD").exists(), "{}", name.display());
        fs::remove_file(name).unwrap();
    }
    recover_now(&fixture.repository);
    assert!(!stored.exists());
    fixture.assert_gone();
}

/// It is how Git begins to make a worktree of that name.
#[test]
fn a_record_that_goes_back_replaces_no_empty_directory() {
    let root = tempfile::tempdir().unwrap();
    let (stored, admin) = (root.path().join("stored"), root.path().join("linked"));
    fs::create_dir(&stored).unwrap();
    fs::write(stored.join("HEAD"), "kept").unwrap();
    let goes_back = || {
        fs::create_dir(&admin).unwrap();
        let (_, whereabouts) = carry_back(&stored, &admin).unwrap_err();
        assert_eq!(whereabouts, Whereabouts::Kept);
        assert!(stored.join("HEAD").exists() && is_free(&admin.join("HEAD")));
        fs::remove_dir(&admin).unwrap();
        carry_back(&stored, &admin).unwrap();
        assert!(admin.join("HEAD").exists() && is_free(&stored));
        fs::rename(&admin, &stored).unwrap();
    };
    goes_back();
    let _fault = fs_safety::fixture_no_exclusive_rename();
    goes_back();
}

#[test]
fn a_worktree_whose_git_record_cannot_be_taken_away_is_put_back() {
    isolated!("a_worktree_whose_git_record_cannot_be_taken_away_is_put_back");
    let fixture = Fixture::new();
    let refusal = fixture
        .remove(|_| {
            fixture.git(&["worktree", "unlock", "linked"]);
            Ok(())
        })
        .unwrap_err();
    assert!(refusal.contains("it has been unlocked"), "{refusal}");
    fixture.assert_whole();

    let admin = fixture.common.join("worktrees/linked");
    let allow = |mode| fs::set_permissions(&admin, fs::Permissions::from_mode(mode)).unwrap();
    let refusal = fixture
        .remove(|_| {
            allow(0o500);
            Ok(())
        })
        .unwrap_err();
    assert!(refusal.contains("couldn't be removed"), "{refusal}");
    assert!(fixture.worktree.join("notes.txt").exists());
    allow(0o700);
    // Its lock couldn't be removed either.
    fixture.recover();
    fixture.assert_whole();
}

#[test]
fn only_the_removed_worktrees_own_git_directory_is_deleted() {
    isolated!("only_the_removed_worktrees_own_git_directory_is_deleted");
    let fixture = Fixture::new();
    let checkout = Root::open(&fixture.worktree).unwrap();
    let admin = Root::open(&fixture.common.join("worktrees/linked")).unwrap();
    let mut removal = Removal::begin(&fixture.common, &checkout, &admin, &[]).unwrap();
    removal.set_aside().unwrap();
    removal.decide().unwrap();
    let (stored, record) = (
        removal.stored_admin(),
        records(&fixture.common).join(removal.id.to_string()),
    );
    fs::create_dir(&stored).unwrap();
    fs::write(stored.join("HEAD"), "another").unwrap();
    removal.delete();
    assert!(stored.join("HEAD").exists() && record.exists());
}

#[test]
fn a_running_removal_is_no_leftover() {
    isolated!("a_running_removal_is_no_leftover");
    let fixture = Fixture::new();
    let checkout = Root::open(&fixture.worktree).unwrap();
    let admin = Root::open(&fixture.common.join("worktrees/linked")).unwrap();
    let mut running = Removal::begin(&fixture.common, &checkout, &admin, &[]).unwrap();
    running.set_aside().unwrap();
    recover(&fixture.repository);
    assert!(running.aside().exists() && !fixture.worktree.exists());
    running.decide().unwrap();
    running.let_go().unwrap();
    assert_eq!(running.put_back("stopped"), "stopped");
    fixture.assert_whole();
}

#[test]
fn a_folder_that_cannot_be_found_or_put_back_is_not_forgotten() {
    isolated!("a_folder_that_cannot_be_found_or_put_back_is_not_forgotten");
    let mut fixture = Fixture::new();
    let disk = fixture.disk();
    fixture.git(&["worktree", "move", "linked", "disk/linked"]);
    fixture.worktree = disk.join("linked");
    let fixture = fixture;
    let aside = fixture.interrupted(|removal| removal.set_aside().unwrap());
    let id = fs::read_dir(records(&fixture.common))
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .find_map(|name| uuid::Uuid::try_parse(name.to_str()?).ok())
        .unwrap();
    let kept = || {
        resume(&fixture.common, id).unwrap_err();
        fixture.git(&["worktree", "prune", "--expire", "now"]);
        assert!(fixture.git(&["worktree", "list"]).contains("linked"));
    };
    // The disk with the worktree isn't mounted yet.
    fixture.while_away(&disk, kept);
    // Someone has made another folder in its place.
    fs::create_dir(&fixture.worktree).unwrap();
    fs::write(fixture.worktree.join("later.txt"), "later").unwrap();
    kept();
    assert!(aside.join("notes.txt").exists());
    fs::remove_dir_all(&fixture.worktree).unwrap();
    resume(&fixture.common, id).unwrap();
    fixture.assert_whole();
}

#[test]
fn finishing_a_removal_leaves_a_later_worktree_of_that_name_alone() {
    isolated!("finishing_a_removal_leaves_a_later_worktree_of_that_name_alone");
    let fixture = Fixture::new();
    fixture.interrupted(|removal| {
        removal.set_aside().unwrap();
        removal.decide().unwrap();
        removal.let_go().unwrap();
    });
    fs::remove_file(fixture.common.join("refs/heads/feature.lock")).unwrap();
    fixture.git(&["worktree", "prune", "--expire", "now"]);
    fixture.git(&["worktree", "add", "linked", "feature"]);
    let moved = fixture.common.join("moved");
    fs::rename(&fixture.worktree, &moved).unwrap();
    recover(&fixture.repository);
    assert!(fixture.common.join("worktrees/linked/index").exists());
}

/// Its record can have the inode of the one that went.
#[test]
fn finishing_a_removal_keeps_the_record_of_a_worktree_elsewhere() {
    isolated!("finishing_a_removal_keeps_the_record_of_a_worktree_elsewhere");
    for elsewhere in [false, true] {
        let fixture = Fixture::new();
        fixture.interrupted(|removal| {
            removal.set_aside().unwrap();
            removal.decide().unwrap();
        });
        fs::create_dir(&fixture.worktree).unwrap();
        fs::write(fixture.worktree.join("later.txt"), "later").unwrap();
        let admin = fixture.common.join("worktrees/linked");
        if elsewhere {
            let marker = fixture.repository.join("elsewhere/.git");
            fs::write(admin.join("gitdir"), format!("{}\n", marker.display())).unwrap();
        }
        recover(&fixture.repository);
        assert_eq!(admin.exists(), elsewhere);
        assert!(fixture.worktree.join("later.txt").exists());
        let deadline = Instant::now() + Duration::from_secs(30);
        while !fixture.settled() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[test]
fn a_link_made_elsewhere_is_no_write_in_the_worktree() {
    isolated!("a_link_made_elsewhere_is_no_write_in_the_worktree");
    let fixture = Fixture::new();
    let file = fixture.worktree.join("notes.txt");
    let link = |name: &str| fs::hard_link(&file, fixture.repository.join(name)).unwrap();
    link("first");
    let before = survey(&fixture.worktree).unwrap();
    link("second");
    assert_eq!(survey(&fixture.worktree).unwrap(), before);
    fs::write(&file, "longer than before").unwrap();
    assert_ne!(survey(&fixture.worktree).unwrap(), before);
}

#[test]
fn a_link_made_elsewhere_is_no_recent_change() {
    isolated!("a_link_made_elsewhere_is_no_recent_change");
    let fixture = Fixture::new();
    let newest = || survey(&fixture.worktree).unwrap().newest();
    // Longer than the clock that files get their times from may stand still.
    let later = || std::thread::sleep(Duration::from_millis(50));
    let file = fixture.worktree.join("notes.txt");
    let link = |name: &str| fs::hard_link(&file, fixture.repository.join(name)).unwrap();
    link("first");
    let before = newest();
    later();
    link("second");
    assert_eq!(newest(), before);
    // Nor is moving the folder, as a removal that is called off does.
    let moved = fixture.repository.join("moved");
    fs::rename(&fixture.worktree, &moved).unwrap();
    fs::rename(&moved, &fixture.worktree).unwrap();
    assert_eq!(newest(), before);
    // A write is one, though the file says that it is old.
    let ignored = File::options()
        .write(true)
        .open(fixture.worktree.join("kept/ignored.txt"))
        .unwrap();
    ignored.set_modified(UNIX_EPOCH).unwrap();
    assert!(newest() > before);
}

#[test]
fn a_write_to_a_file_linked_only_in_the_folder_shows() {
    let root = tempfile::tempdir().unwrap();
    let folder = root.path().join("folder");
    fs::create_dir_all(folder.join("deep")).unwrap();
    let file = folder.join("file");
    fs::write(&file, "one").unwrap();
    fs::hard_link(&file, folder.join("deep/link")).unwrap();
    // As `cp -p` does, which keeps the time of what it copies.
    let write = |text: &str| {
        std::thread::sleep(Duration::from_millis(50));
        let mut file = File::options().write(true).open(&file).unwrap();
        file.write_all(text.as_bytes()).unwrap();
        file.set_modified(UNIX_EPOCH).unwrap();
    };
    write("two");
    let before = survey(&folder).unwrap();
    write("six");
    let after = survey(&folder).unwrap();
    assert!(after.newest() > before.newest());
    assert_ne!(after, before);
    // With a link outside, whoever has that one may have changed the time.
    fs::hard_link(&file, root.path().join("outside")).unwrap();
    let shared = survey(&folder).unwrap();
    assert!(shared.newest() < after.newest());
}

#[test]
fn a_survey_can_be_given_up() {
    let folder = tempfile::tempdir().unwrap();
    let cancellation = CancellationToken::new();
    let survey = || survey_unless(folder.path(), SystemTime::now(), &cancellation);
    survey().unwrap();
    cancellation.cancel();
    survey().unwrap_err();
}

#[test]
fn a_worktree_that_was_being_made_goes_unless_it_is_whole() {
    isolated!("a_worktree_that_was_being_made_goes_unless_it_is_whole");
    let fixture = Fixture::new();
    let made = fixture.repository.join("made");
    let stop = |steps: usize| {
        let mut removal = fixture.attempt(&made);
        if steps > 0 {
            fixture.make(removal.reason().trim_end());
        }
        if steps > 1 {
            removal.adopt().unwrap();
            removal.take_unused(&made).unwrap();
        }
        if steps > 2 {
            fs::write(removal.aside().join("notes.txt"), "all").unwrap();
            removal.undecide().unwrap();
        }
        if steps > 3 {
            removal.return_folder().unwrap();
        }
        drop(removal);
        fixture.recover();
        (
            made.exists(),
            fixture.git(&["worktree", "list"]).contains("/made "),
        )
    };
    for steps in 0..3 {
        assert_eq!(stop(steps), (false, false), "{steps}");
    }
    for steps in 3..5 {
        assert_eq!(stop(steps), (true, true), "{steps}");
        assert_eq!(fs::read_to_string(made.join("notes.txt")).unwrap(), "all");
        assert!(!fixture.common.join("worktrees/made/locked").exists());
        fixture.git(&["worktree", "remove", "--force", "made"]);
    }
}

/// It was whole when the daemon stopped, but something is in its place now.
#[test]
fn a_whole_worktree_waits_until_its_place_is_free() {
    isolated!("a_whole_worktree_waits_until_its_place_is_free");
    let fixture = Fixture::new();
    let made = fixture.repository.join("made");
    let mut removal = fixture.attempt(&made);
    fixture.make(removal.reason().trim_end());
    removal.adopt().unwrap();
    removal.take_unused(&made).unwrap();
    let (id, aside) = (removal.id, removal.aside());
    fs::write(aside.join("notes.txt"), "all").unwrap();
    removal.undecide().unwrap();
    drop(removal);

    fs::write(&made, "mine").unwrap();
    resume(&fixture.common, id).unwrap_err();
    assert_eq!(fs::read_to_string(&made).unwrap(), "mine");
    fs::remove_file(&made).unwrap();
    fs::create_dir(&made).unwrap();
    fs::write(made.join("mine"), "mine").unwrap();
    resume(&fixture.common, id).unwrap_err();
    assert_eq!(fs::read_to_string(made.join("mine")).unwrap(), "mine");
    assert_eq!(fs::read_to_string(aside.join("notes.txt")).unwrap(), "all");

    fs::remove_dir_all(&made).unwrap();
    resume(&fixture.common, id).unwrap();
    assert_eq!(fs::read_to_string(made.join("notes.txt")).unwrap(), "all");
    assert!(!fixture.common.join("worktrees/made/locked").exists());
    assert!(fixture.settled());
}

#[test]
fn taking_back_a_worktree_can_be_cut_short_too() {
    isolated!("taking_back_a_worktree_can_be_cut_short_too");
    let fixture = Fixture::new();
    let made = fixture.repository.join("made");
    for files_moved in [false, true] {
        let mut removal = fixture.attempt(&made);
        fixture.make(removal.reason().trim_end());
        removal.adopt().unwrap();
        removal.take_unused(&made).unwrap();
        fs::write(removal.aside().join("notes.txt"), "some").unwrap();
        fs::rename(removal.admin(), removal.stored_admin()).unwrap();
        if files_moved {
            fs::rename(removal.aside(), removal.stored()).unwrap();
        }
        drop(removal);
        // Someone may have the place by now.
        fs::create_dir(&made).unwrap();
        fs::write(made.join("mine"), "mine").unwrap();
        fixture.recover();
        assert_eq!(fs::read_to_string(made.join("mine")).unwrap(), "mine");
        assert!(!fixture.git(&["worktree", "list"]).contains("/made "));
        fs::remove_dir_all(&made).unwrap();
    }
}

#[test]
fn a_worktree_someone_already_uses_stays_as_it_is() {
    isolated!("a_worktree_someone_already_uses_stays_as_it_is");
    let fixture = Fixture::new();
    let made = fixture.repository.join("made");
    let error = make_whole(
        &fixture.repository,
        &made,
        |lock| {
            fixture.make(lock);
            fs::write(made.join("mine"), "mine").map_err(|error| error.to_string())
        },
        |_| panic!("nothing is written in there"),
    )
    .unwrap_err();
    assert!(error.contains("Something wrote"), "{error}");
    assert_eq!(fs::read_to_string(made.join("mine")).unwrap(), "mine");
    assert!(fixture.settled());
}

#[test]
fn a_worktree_git_could_not_finish_making_leaves_nothing() {
    isolated!("a_worktree_git_could_not_finish_making_leaves_nothing");
    let fixture = Fixture::new();
    let made = fixture.repository.join("made");
    let admin = fixture.common.join("worktrees/made");
    // Git writes its lock first and these after it, the last one first here.
    let cut_short = |lock: &str, missing: &[&str]| {
        fixture.make(lock);
        for name in missing {
            fs::remove_file(admin.join(name)).unwrap();
        }
    };
    for missing in [&["HEAD"][..], &["HEAD", "commondir"]] {
        let removal = fixture.attempt(&made);
        cut_short(removal.reason().trim_end(), missing);
        drop(removal);
        fixture.recover();
        assert!(!made.exists() && !admin.exists(), "{missing:?}");
        // Git alone was stopped.
        let error = make_whole(
            &fixture.repository,
            &made,
            |lock| {
                cut_short(lock, missing);
                Err("stopped".into())
            },
            |_| panic!("there is nothing to fill"),
        );
        assert_eq!(error, Err("stopped".into()));
        fixture.recover();
        assert!(!made.exists() && !admin.exists(), "{missing:?}");
    }
    // Before its folder leads anywhere, only an empty one goes.
    for (written, missing) in [
        (false, &["HEAD", "commondir", "gitdir"][..]),
        (false, &["HEAD", "commondir"][..]),
        (true, &["HEAD", "commondir"][..]),
    ] {
        let removal = fixture.attempt(&made);
        cut_short(removal.reason().trim_end(), missing);
        fs::remove_file(made.join(".git")).unwrap();
        if written {
            fs::write(made.join("mine"), "mine").unwrap();
        }
        drop(removal);
        fixture.recover();
        assert_eq!((made.exists(), admin.exists()), (written, false));
    }
    assert_eq!(fs::read_to_string(made.join("mine")).unwrap(), "mine");
}

#[test]
fn a_worktree_someone_else_made_there_is_not_taken_for_the_attempt() {
    isolated!("a_worktree_someone_else_made_there_is_not_taken_for_the_attempt");
    let fixture = Fixture::new();
    let made = fixture.repository.join("made");
    let lock = fixture.common.join("worktrees/made/locked");
    // Git is still making the first of these.
    for reason in [Some("initializing"), None] {
        let removal = fixture.attempt(&made);
        fixture.make("initializing");
        if reason.is_none() {
            fixture.git(&["worktree", "unlock", "made"]);
        }
        drop(removal);
        fixture.recover();
        assert!(made.join(".git").exists());
        assert_eq!(lock.exists(), reason.is_some());
        fixture.git(&["worktree", "remove", "--force", "--force", "made"]);
    }
    // What the attempt had set aside leads to Git's directory for the later
    // one, which has the same name.
    let mut removal = fixture.attempt(&made);
    fixture.make(removal.reason().trim_end());
    removal.adopt().unwrap();
    removal.take_unused(&made).unwrap();
    let aside = removal.aside();
    drop(removal);
    fixture.git(&["worktree", "unlock", "made"]);
    fixture.git(&["worktree", "prune", "--expire", "now"]);
    fixture.git(&["worktree", "add", "--detach", "made", "main"]);
    fixture.recover();
    assert!(!aside.exists());
    assert_eq!(fs::read_to_string(made.join("notes.txt")).unwrap(), "old");
    assert!(fixture.git(&["worktree", "list"]).contains("/made "));
}

#[test]
fn a_file_written_until_the_folder_was_out_of_sight_stays() {
    isolated!("a_file_written_until_the_folder_was_out_of_sight_stays");
    let fixture = Fixture::new();
    let made = fixture.repository.join("made");
    for moved in [false, true] {
        let removal = fixture.attempt(&made);
        fixture.make(removal.reason().trim_end());
        fs::write(made.join("mine"), "mine").unwrap();
        if moved {
            // It stopped before it looked at what is in there.
            fs::rename(&made, removal.aside()).unwrap();
        }
        drop(removal);
        fixture.recover();
        assert_eq!(fs::read_to_string(made.join("mine")).unwrap(), "mine");
        assert!(fixture.git(&["worktree", "list"]).contains("/made "));
        assert!(!fixture.common.join("worktrees/made/locked").exists());
        fixture.git(&["worktree", "remove", "--force", "made"]);
    }
}

#[test]
fn files_stay_unless_the_record_says_that_they_go() {
    isolated!("files_stay_unless_the_record_says_that_they_go");
    let fixture = Fixture::new();
    let made = fixture.repository.join("made");
    let mut removal = fixture.attempt(&made);
    fixture.make(removal.reason().trim_end());
    removal.adopt().unwrap();
    removal.take_unused(&made).unwrap();
    let (id, aside) = (removal.id, removal.aside());
    fs::write(aside.join("notes.txt"), "all").unwrap();
    removal.undecide().unwrap();
    // The disk takes no more writes.
    removal.file = File::open(records(&fixture.common).join(id.to_string())).unwrap();
    let error = removal.give_up(&made, "stopped".into());
    assert!(
        error.starts_with("stopped. What was made is left"),
        "{error}"
    );
    assert_eq!(fs::read_to_string(aside.join("notes.txt")).unwrap(), "all");
    // The record still says that the folder is whole.
    resume(&fixture.common, id).unwrap();
    assert_eq!(fs::read_to_string(made.join("notes.txt")).unwrap(), "all");
    assert!(fixture.settled());
}

#[test]
fn a_worktree_made_on_a_disk_that_is_away_is_not_forgotten() {
    isolated!("a_worktree_made_on_a_disk_that_is_away_is_not_forgotten");
    let fixture = Fixture::new();
    let disk = fixture.disk();
    let made = disk.join("made");
    for checked in [false, true] {
        let mut removal = fixture.attempt(&made);
        fixture.make_at("disk/made", removal.reason().trim_end());
        if checked {
            removal.adopt().unwrap();
            removal.take_unused(&made).unwrap();
        }
        let (id, aside) = (removal.id, removal.aside());
        drop(removal);
        fixture.while_away(&disk, || {
            resume(&fixture.common, id).unwrap_err();
            assert!(fixture.common.join("worktrees/made/locked").exists());
        });
        fixture.recover();
        assert!(!made.exists() && !aside.exists());
        assert!(!fixture.common.join("worktrees/made").exists());
    }
}

#[test]
fn whoever_asked_hears_where_a_folder_is_that_could_not_be_put_back() {
    isolated!("whoever_asked_hears_where_a_folder_is_that_could_not_be_put_back");
    let fixture = Fixture::new();
    let made = fixture.repository.join("made");
    let mut removal = fixture.attempt(&made);
    fixture.make(removal.reason().trim_end());
    fs::write(made.join("mine"), "mine").unwrap();
    removal.adopt().unwrap();
    let error = removal.take_unused(&made).unwrap_err().to_string();
    // Someone makes another folder in its place.
    fs::create_dir(&made).unwrap();
    fs::write(made.join("later"), "later").unwrap();
    let aside = removal.aside();
    let told = removal.give_up(&made, error.clone());
    assert!(told.starts_with(&error), "{told}");
    assert_eq!(told.matches("Something wrote").count(), 1, "{told}");
    assert!(told.contains(aside.to_str().unwrap()), "{told}");
    assert_eq!(fs::read_to_string(aside.join("mine")).unwrap(), "mine");
    assert_eq!(fs::read_to_string(made.join("later")).unwrap(), "later");
}

/// Git itself would delete a clean worktree, and what it ignores with it.
#[test]
fn forgetting_a_missing_worktree_keeps_a_folder_that_is_back() {
    isolated!("forgetting_a_missing_worktree_keeps_a_folder_that_is_back");
    let fixture = Fixture::new();
    fixture.git(&["-C", "linked", "checkout", "--", "notes.txt"]);
    fixture.git(&["worktree", "add", "-b", "other", "other"]);
    let ignored = fixture.worktree.join("kept/ignored.txt");
    let admin = fixture.common.join("worktrees/linked");
    assert_eq!(fixture.git(&["-C", "linked", "status", "--porcelain"]), "");
    let forget = || fixture.missing().forget();
    let error = forget().unwrap_err();
    assert!(error.contains("its folder is back"), "{error}");
    assert_eq!(fs::read_to_string(&ignored).unwrap(), "mine");

    // One found locked once it is taken is put back whole.
    let away = fixture.repository.join("away");
    fs::rename(&fixture.worktree, &away).unwrap();
    fixture.git(&["worktree", "lock", "linked"]);
    let error = forget().unwrap_err();
    assert!(error.contains("it has been locked"), "{error}");
    fixture.git(&["worktree", "unlock", "linked"]);
    fs::rename(&away, &fixture.worktree).unwrap();
    assert_eq!(fixture.git(&["-C", "linked", "status", "--porcelain"]), "");

    fs::rename(&fixture.worktree, &away).unwrap();
    forget().unwrap();
    assert!(!admin.exists());
    assert_eq!(fs::read_dir(records(&fixture.common)).unwrap().count(), 0);
    let listed = fixture.git(&["worktree", "list", "--porcelain"]);
    assert!(!listed.contains("/linked"), "{listed}");
    assert!(listed.contains("refs/heads/other"), "{listed}");
    assert_eq!(
        fs::read_to_string(away.join("kept/ignored.txt")).unwrap(),
        "mine"
    );
}

#[test]
fn a_record_whose_removal_was_interrupted_goes_back() {
    isolated!("a_record_whose_removal_was_interrupted_goes_back");
    let fixture = Fixture::new();
    let away = fixture.repository.join("away");
    let worktrees = fixture.common.join("worktrees");
    let notes = || fs::read_dir(records(&fixture.common)).unwrap().count();
    let listed = || fixture.git(&["worktree", "list"]).contains("/linked ");
    for back in [false, true] {
        fs::rename(&fixture.worktree, &away).unwrap();
        fixture.taken(|_| {});
        assert!(!listed());
        // As Git does with the last one in it.
        fs::remove_dir(&worktrees).unwrap();
        if back {
            fs::rename(&away, &fixture.worktree).unwrap();
        }
        recover_now(&fixture.common);
        assert!(listed());
        assert_eq!(notes(), 0);
        if !back {
            fs::rename(&away, &fixture.worktree).unwrap();
        }
        fixture.assert_whole();
    }

    // Nothing at its place is replaced, whatever it is.
    let admin = worktrees.join("linked");
    let stored = fixture.taken(|_| {});
    fs::create_dir(&admin).unwrap();
    recover_now(&fixture.common);
    assert!(stored.join("HEAD").exists() && is_free(&admin.join("HEAD")));
    fs::remove_dir(&admin).unwrap();
    // Nor is there ever a second record for one path.
    let later = worktrees.join("later");
    fs::create_dir(&later).unwrap();
    fs::copy(stored.join("gitdir"), later.join("gitdir")).unwrap();
    recover_now(&fixture.common);
    assert!(stored.join("HEAD").exists() && is_free(&admin));
    fs::remove_dir_all(&later).unwrap();
    recover_now(&fixture.common);
    fixture.assert_whole();
}

#[test]
fn a_record_that_was_to_go_is_deleted_only_while_the_folder_is_gone() {
    isolated!("a_record_that_was_to_go_is_deleted_only_while_the_folder_is_gone");
    let fixture = Fixture::new();
    let away = fixture.repository.join("away");
    fs::rename(&fixture.worktree, &away).unwrap();
    let stored = fixture.taken(|taken| {
        // Another one that looks now leaves it alone.
        recover_now(&fixture.common);
        assert!(taken.stored().exists());
        taken.decide().unwrap();
    });
    // Some of it is gone by then.
    fs::remove_file(stored.join("HEAD")).unwrap();
    fs::rename(&away, &fixture.worktree).unwrap();
    recover_now(&fixture.common);
    assert!(stored.join("gitdir").exists());
    fs::rename(&fixture.worktree, &away).unwrap();
    recover_now(&fixture.common);
    assert!(!stored.exists());
    assert_eq!(fs::read_dir(records(&fixture.common)).unwrap().count(), 0);
}

/// Whoever looked at what a record holds means that very one.
#[test]
fn only_the_record_that_was_looked_at_is_removed() {
    isolated!("only_the_record_that_was_looked_at_is_removed");
    let fixture = Fixture::new();
    fs::rename(&fixture.worktree, fixture.repository.join("away")).unwrap();
    let record = fixture.missing();
    let admin = record.admin().to_owned();
    // Kept, so that the later one can't get its inode.
    let first = fixture.common.join("first");
    fs::rename(&admin, &first).unwrap();
    let error = record.forget().unwrap_err();
    assert!(error.contains("already gone"), "{error}");
    assert!(!error.contains("was kept"), "{error}");

    fs::create_dir(&admin).unwrap();
    for file in ["HEAD", "commondir", "gitdir"] {
        fs::copy(first.join(file), admin.join(file)).unwrap();
    }
    assert!(!record.is_there());
    let error = record.forget().unwrap_err();
    assert!(error.contains("was kept: it changed"), "{error}");
    assert!(admin.join("HEAD").exists());
    fixture.missing().forget().unwrap();
    assert!(!admin.exists());
}

/// The person hears where it is, rather than that nothing was done.
#[test]
fn a_record_that_cannot_be_put_back_is_named() {
    isolated!("a_record_that_cannot_be_put_back_is_named");
    let fixture = Fixture::new();
    let record = fixture.missing();
    let admin = record.admin();
    let mut told = String::new();
    let stored = fixture.taken(|taken| {
        fs::create_dir(admin).unwrap();
        told = taken.put_back("its folder is back").unwrap_err();
    });
    let advice = format!("Move {} to {}", stored.display(), admin.display());
    assert!(told.contains(&advice), "{told}");
    assert!(!told.contains("was kept"), "{told}");
    assert!(!record.is_there());

    // The daemon tries again.
    fs::remove_dir(admin).unwrap();
    recover_now(&fixture.common);
    assert!(record.is_there());
    fixture.assert_whole();
}

#[test]
fn a_lock_is_only_abandoned_once_its_record_is_gone() {
    isolated!("a_lock_is_only_abandoned_once_its_record_is_gone");
    let fixture = Fixture::new();
    let made = fixture.repository.join("made");
    let removal = fixture.attempt(&made);
    let (id, reason) = (removal.id, removal.reason());
    let unfinished = Some(Progress::Unmade(removal.aside()));
    let progress = || underway(&fixture.repository, &made, &reason);
    assert_eq!(progress(), Some(Progress::Running));
    drop(removal);
    assert_eq!(progress(), unfinished);
    let record = records(&fixture.common).join(id.to_string());
    fs::remove_file(&record).unwrap();
    // One that can't be opened may still say where the files are.
    std::os::unix::fs::symlink("nowhere", &record).unwrap();
    assert_eq!(progress(), unfinished);
    fs::remove_file(&record).unwrap();
    assert_eq!(progress(), Some(Progress::Abandoned(None)));
    // A deletion's files are in no snapshot yet.
    let deleting = format!("{HELD} ({id})");
    assert_eq!(
        underway(&fixture.repository, &made, &deleting),
        Some(Progress::Abandoned(Some(
            fixture.repository.join(hidden(id))
        )))
    );
    assert_eq!(underway(&fixture.repository, &made, "mine"), None);
}

#[test]
fn a_record_stays_while_its_lock_cannot_be_removed() {
    isolated!("a_record_stays_while_its_lock_cannot_be_removed");
    let fixture = Fixture::new();
    let made = fixture.repository.join("made");
    let mut removal = fixture.attempt(&made);
    fixture.make(removal.reason().trim_end());
    removal.adopt().unwrap();
    removal.take_unused(&made).unwrap();
    removal.undecide().unwrap();
    let id = removal.id;
    drop(removal);
    let admin = fixture.common.join("worktrees/made");
    fs::set_permissions(&admin, fs::Permissions::from_mode(0o500)).unwrap();
    resume(&fixture.common, id).unwrap_err();
    assert!(made.exists() && records(&fixture.common).join(id.to_string()).exists());
    fs::set_permissions(&admin, fs::Permissions::from_mode(0o700)).unwrap();
    resume(&fixture.common, id).unwrap();
    assert!(!admin.join("locked").exists() && fixture.settled());
}

#[test]
fn a_folder_deleted_by_hand_is_not_waited_for() {
    isolated!("a_folder_deleted_by_hand_is_not_waited_for");
    let fixture = Fixture::new();
    let mut told_apart = false;
    let aside = fixture.interrupted(|removal| {
        removal.set_aside().unwrap();
        told_apart = removal.record.within.is_some();
    });
    if !told_apart {
        // Without the time a directory was made, a disk may just be away.
        return;
    }
    fs::remove_dir_all(&aside).unwrap();
    fixture.recover();
    // What Git keeps of it is left to the person, who can remove it now.
    assert!(!fixture.common.join("worktrees/linked/locked").exists());
    assert!(fixture.git(&["worktree", "list"]).contains("linked"));
    fixture.git(&["worktree", "remove", "linked"]);
    fixture.assert_gone();

    let made = fixture.repository.join("made");
    let mut removal = fixture.attempt(&made);
    fixture.make(removal.reason().trim_end());
    removal.adopt().unwrap();
    removal.take_unused(&made).unwrap();
    fs::remove_dir_all(removal.aside()).unwrap();
    drop(removal);
    fixture.recover();
    assert!(!fixture.common.join("worktrees/made/locked").exists());
    fixture.git(&["worktree", "remove", "made"]);
}

#[test]
fn a_decided_removal_ends_though_its_files_were_deleted_by_hand() {
    isolated!("a_decided_removal_ends_though_its_files_were_deleted_by_hand");
    let fixture = Fixture::new();
    let mut told_apart = false;
    let aside = fixture.interrupted(|removal| {
        removal.set_aside().unwrap();
        removal.decide().unwrap();
        told_apart = removal.record.within.is_some();
    });
    if !told_apart {
        return;
    }
    fs::remove_dir_all(&aside).unwrap();
    fixture.recover();
    fixture.assert_gone();
}

/// What stands in for a rename that replaces nothing where there is none.
#[test]
fn a_link_takes_no_name_that_something_has() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().canonicalize().unwrap();
    let root = Root::open(&path).unwrap();
    let (from, to) = (OsStr::new("unfinished"), OsStr::new("locked"));
    fs::write(path.join(from), "ours").unwrap();
    fs::write(path.join(to), "theirs").unwrap();
    let error = link_name(&root, from, to).unwrap_err();
    assert_eq!(error.to_string(), "it has been locked");
    assert_eq!(fs::read_to_string(path.join(to)).unwrap(), "theirs");
    fs::remove_file(path.join(to)).unwrap();
    link_name(&root, from, to).unwrap();
    fs::remove_file(path.join(from)).unwrap();
    assert_eq!(fs::read_to_string(path.join(to)).unwrap(), "ours");
}

#[test]
fn a_file_system_without_a_call_is_told_from_one_that_fails() {
    for code in [libc::EINVAL, libc::ENOSYS, libc::EOPNOTSUPP] {
        assert!(synced(Err(io::Error::from_raw_os_error(code))).is_ok());
    }
    for code in [libc::EIO, libc::ENOSPC] {
        assert!(synced(Err(io::Error::from_raw_os_error(code))).is_err());
    }
}

#[test]
fn a_folder_is_only_where_it_was_seen() {
    use Whereabouts::{Kept, Moved, Unknown};
    let looks = [Some(true), Some(false), None];
    let told = looks.map(|at_place| looks.map(|at_hidden| whereabouts(at_place, at_hidden)));
    assert_eq!(
        told,
        [
            [Unknown, Kept, Unknown],
            [Moved, Unknown, Unknown],
            [Unknown, Unknown, Unknown],
        ]
    );
}

#[test]
fn a_folder_that_may_have_been_taken_away_keeps_its_record() {
    isolated!("a_folder_that_may_have_been_taken_away_keeps_its_record");
    let mut fixture = Fixture::new();
    let disk = fixture.disk();
    fixture.git(&["worktree", "move", "linked", "disk/linked"]);
    fixture.worktree = disk.join("linked");
    let allow = |mode| fs::set_permissions(&disk, fs::Permissions::from_mode(mode)).unwrap();
    let mark = fixture.common.join("worktrees/linked/locked");
    let mut id = None;
    fixture.interrupted(|removal| {
        id = Some(removal.id);
        // Neither the rename nor a look at either place gets through.
        allow(0);
        let error = removal.set_aside().unwrap_err();
        assert!(error.contains("It isn't certain"), "{error}");
        assert!(error.contains(removal.aside().to_str().unwrap()), "{error}");
        assert!(removal.keep && mark.exists());
    });
    let id = id.unwrap();
    resume(&fixture.common, id).unwrap_err();
    assert!(mark.exists() && records(&fixture.common).join(id.to_string()).exists());
    allow(0o700);
    resume(&fixture.common, id).unwrap();
    fixture.assert_whole();
}

#[test]
fn a_lock_that_cannot_be_read_is_not_taken_for_none() {
    isolated!("a_lock_that_cannot_be_read_is_not_taken_for_none");
    let fixture = Fixture::new();
    let made = fixture.repository.join("made");
    let removal = fixture.attempt(&made);
    fixture.make(removal.reason().trim_end());
    let id = removal.id;
    drop(removal);
    let mark = fixture.common.join("worktrees/made/locked");
    fs::set_permissions(&mark, fs::Permissions::from_mode(0o000)).unwrap();
    resume(&fixture.common, id).unwrap_err();
    assert!(made.exists() && records(&fixture.common).join(id.to_string()).exists());
    fs::set_permissions(&mark, fs::Permissions::from_mode(0o600)).unwrap();
    fixture.recover();
    assert!(!made.exists() && !mark.exists());
}

#[test]
fn a_decided_removal_is_told_from_one_that_is_undone() {
    isolated!("a_decided_removal_is_told_from_one_that_is_undone");
    let fixture = Fixture::new();
    let mut reason = String::new();
    let aside = fixture.interrupted(|removal| {
        removal.set_aside().unwrap();
        removal.decide().unwrap();
        reason = removal.reason();
    });
    assert_eq!(
        underway(&fixture.repository, &fixture.worktree, &reason),
        Some(Progress::Decided(aside))
    );
    fixture.recover();
    fixture.assert_gone();
}

#[test]
fn a_folder_that_cannot_go_back_keeps_its_record_unless_it_was_to_go() {
    isolated!("a_folder_that_cannot_go_back_keeps_its_record_unless_it_was_to_go");
    let fixture = Fixture::new();
    for decided in [false, true] {
        let checkout = Root::open(&fixture.worktree).unwrap();
        let admin = Root::open(&fixture.common.join("worktrees/linked")).unwrap();
        let mut removal = Removal::begin(&fixture.common, &checkout, &admin, &[]).unwrap();
        removal.set_aside().unwrap();
        if decided {
            removal.decide().unwrap();
        }
        let (id, aside) = (removal.id, removal.aside());
        let record = records(&fixture.common).join(id.to_string());
        // Nothing more can be written to it, nor can the folder go back.
        removal.file = File::open(&record).unwrap();
        fs::create_dir(&fixture.worktree).unwrap();
        fs::write(fixture.worktree.join("later.txt"), "later").unwrap();
        let told = removal.put_back("stopped");
        assert!(told.contains(aside.to_str().unwrap()), "{told}");
        assert_eq!(record.exists(), !decided);
        assert!(aside.join("notes.txt").exists());
        fs::remove_dir_all(&fixture.worktree).unwrap();
        if !decided {
            resume(&fixture.common, id).unwrap();
            fixture.assert_whole();
        }
    }
}

#[test]
fn a_failed_rename_is_only_believed_if_it_was_answered() {
    for code in [libc::EIO, libc::ETIMEDOUT, libc::ESTALE] {
        assert!(is_unanswered(&io::Error::from_raw_os_error(code)));
    }
    for code in [libc::EXDEV, libc::EBUSY, libc::EACCES] {
        assert!(!is_unanswered(&io::Error::from_raw_os_error(code)));
    }
}

#[test]
fn a_lock_that_cannot_be_read_is_named_and_leaves_no_records() {
    isolated!("a_lock_that_cannot_be_read_is_named_and_leaves_no_records");
    let fixture = Fixture::new();
    fixture.git(&["worktree", "lock", "--reason", "mine", "linked"]);
    let mark = fixture.common.join("worktrees/linked/locked");
    fs::set_permissions(&mark, fs::Permissions::from_mode(0o000)).unwrap();
    let made = fixture.repository.join("made");
    for _ in 0..2 {
        let error = make_whole(
            &fixture.repository,
            &made,
            |_| panic!("it couldn't be told apart"),
            |_| panic!("there is nothing to fill"),
        )
        .unwrap_err();
        assert!(error.contains(mark.to_str().unwrap()), "{error}");
        assert!(!made.exists() && fixture.settled());
    }
}
