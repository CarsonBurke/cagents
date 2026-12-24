use super::*;
use crate::worktree_cleanup::{
    FencedTarget, WRITTEN_MEANWHILE, remove_fenced_checkout, tests::fixture_git,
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

    fn assert_whole(&self) {
        let read = |name: &str| fs::read_to_string(self.worktree.join(name)).unwrap();
        assert_eq!(
            (read("notes.txt"), read("kept/ignored.txt")),
            ("new".into(), "mine".into())
        );
        assert_eq!(
            self.git(&["-C", "linked", "status", "--porcelain"]),
            " M notes.txt\n"
        );
        // Neither lock is in the way of a commit.
        self.git(&["-C", "linked", "update-ref", "HEAD", "HEAD"]);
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
    running.let_go();
    assert_eq!(running.put_back("stopped"), "stopped");
    fixture.assert_whole();
}

#[test]
fn a_folder_that_cannot_be_found_or_put_back_is_not_forgotten() {
    isolated!("a_folder_that_cannot_be_found_or_put_back_is_not_forgotten");
    let fixture = Fixture::new();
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
    // As when the disk with the worktree isn't mounted yet.
    let elsewhere = fixture.common.join("elsewhere");
    fs::rename(&aside, &elsewhere).unwrap();
    kept();
    fs::rename(&elsewhere, &aside).unwrap();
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
        removal.let_go();
    });
    fs::remove_file(fixture.common.join("refs/heads/feature.lock")).unwrap();
    fixture.git(&["worktree", "prune", "--expire", "now"]);
    fixture.git(&["worktree", "add", "linked", "feature"]);
    let moved = fixture.common.join("moved");
    fs::rename(&fixture.worktree, &moved).unwrap();
    recover(&fixture.repository);
    assert!(fixture.common.join("worktrees/linked/index").exists());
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
    let record = || Record {
        version: VERSION,
        being_made: true,
        path: made.as_os_str().as_bytes().to_vec(),
        admin: Vec::new(),
        made: Made { inode: 0, at: None },
        locks: Vec::new(),
    };
    let stop = |steps: usize| {
        let mut removal = Removal::write(&fixture.common, &made, record(), DECIDED).unwrap();
        if steps > 0 {
            fixture.git(&[
                "worktree",
                "add",
                "--detach",
                "--no-checkout",
                "made",
                "main",
            ]);
        }
        if steps > 1 {
            removal.adopt(&made).unwrap();
            removal.set_aside().unwrap();
        }
        if steps > 2 {
            fs::write(removal.aside().join("notes.txt"), "all").unwrap();
            removal.undecide().unwrap();
        }
        if steps > 3 {
            removal.return_folder().unwrap();
        }
        removal.keep = true;
        drop(removal);
        recover(&fixture.common);
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while !fixture.settled() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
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

#[test]
fn a_worktree_someone_already_uses_stays_as_it_is() {
    isolated!("a_worktree_someone_already_uses_stays_as_it_is");
    let fixture = Fixture::new();
    let made = fixture.repository.join("made");
    let error = make_whole(
        &fixture.repository,
        &made,
        || {
            fixture.git(&[
                "worktree",
                "add",
                "--detach",
                "--no-checkout",
                "made",
                "main",
            ]);
            fs::write(made.join("mine"), "mine").map_err(|error| error.to_string())
        },
        |_| panic!("nothing is written in there"),
    )
    .unwrap_err();
    assert!(error.contains("Something wrote"), "{error}");
    assert_eq!(fs::read_to_string(made.join("mine")).unwrap(), "mine");
    assert!(fixture.settled());
}
