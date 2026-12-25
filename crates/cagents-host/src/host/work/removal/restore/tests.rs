use super::*;
use crate::{
    host::work::{holders::tests::git, removal::analysis},
    worktree_content::Request,
};

struct Fixture {
    _directory: tempfile::TempDir,
    repository: PathBuf,
    worktree: PathBuf,
}

impl Fixture {
    /// A worktree on `feature` with a staged change, a later change to the
    /// same file, a deleted file and a new one.
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let worktree = directory
            .path()
            .canonicalize()
            .unwrap()
            .join("feature tree");
        Self::at(directory, worktree)
    }

    fn at(directory: tempfile::TempDir, worktree: PathBuf) -> Self {
        let repository = directory.path().canonicalize().unwrap().join("project");
        let place = worktree.to_str().unwrap();
        std::fs::create_dir(&repository).unwrap();
        git(&repository, &["init", "-q", "-b", "main"]);
        std::fs::write(repository.join("kept"), "one\n").unwrap();
        std::fs::write(repository.join("dropped"), "one\n").unwrap();
        git(&repository, &["add", "."]);
        git(&repository, &["commit", "-q", "-m", "Begin"]);
        git(
            &repository,
            &["worktree", "add", "-q", "-b", "feature", place],
        );
        std::fs::write(worktree.join("kept"), "two\n").unwrap();
        git(&worktree, &["add", "kept"]);
        std::fs::write(worktree.join("kept"), "three\n").unwrap();
        std::fs::remove_file(worktree.join("dropped")).unwrap();
        std::fs::create_dir(worktree.join("new")).unwrap();
        std::fs::write(worktree.join("new/file"), "new\n").unwrap();
        Self {
            _directory: directory,
            repository,
            worktree,
        }
    }

    /// Keeps the worktree's work as a removal does, and removes it.
    fn remove(&self) -> String {
        self.remove_keeping(&[])
    }

    fn remove_keeping(&self, abandoned: &[String]) -> String {
        let cancellation = CancellationToken::new();
        let request = Request {
            path: self.worktree.clone(),
            targets: Vec::new(),
            merged_head: None,
        };
        let token = analysis::inspect(&request, &cancellation)
            .unwrap()
            .token
            .unwrap();
        let snapshot = analysis::snapshot(&request, &token, abandoned, &cancellation).unwrap();
        self.discard();
        snapshot.refname
    }

    /// Removes the worktree and keeps nothing of it.
    fn discard(&self) {
        let place = self.worktree.to_str().unwrap();
        git(&self.repository, &["worktree", "remove", "--force", place]);
    }

    /// Has Git make the worktree without files for a restore that locks it so.
    fn add(&self, lock: &str) {
        let place = self.worktree.to_str().unwrap();
        git(
            &self.repository,
            &[
                "worktree",
                "add",
                "-q",
                "--no-checkout",
                "--lock",
                "--reason",
                lock,
                place,
                "feature",
            ],
        );
    }

    fn make_whole(&self, fill: impl FnOnce(&Path) -> Result<(), String>) -> Result<(), String> {
        let make = |lock: &str| {
            self.add(lock);
            Ok(())
        };
        crate::worktree_cleanup::make_whole(&self.repository, &self.worktree, make, fill)
    }

    /// Waits until nothing is left of what was cut short. Its files go behind
    /// the caller's back.
    fn assert_tidy(&self) {
        let left = || {
            let beside = std::fs::read_dir(self.worktree.parent().unwrap()).unwrap();
            let records = self.repository.join(".git/cagents/removals");
            beside
                .map(|entry| entry.unwrap().file_name())
                .filter(|name| name.to_string_lossy().starts_with(".cagents-"))
                .chain(
                    std::fs::read_dir(records)
                        .unwrap()
                        .map(|entry| entry.unwrap().file_name()),
                )
                .collect::<Vec<_>>()
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !left().is_empty() {
            assert!(std::time::Instant::now() < deadline, "{:?}", left());
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    fn restore(&self, snapshot: &str) -> Result<Restored, String> {
        restore(
            &Restore {
                project: self.repository.clone(),
                snapshot: snapshot.to_owned(),
            },
            &CancellationToken::new(),
        )
    }

    fn status(&self) -> String {
        read(
            &self.worktree,
            &["status", "--porcelain=v2", "--branch", "-uall"],
            &CancellationToken::new(),
        )
        .unwrap()
    }
}

#[test]
fn a_removed_worktree_comes_back_as_it_was() {
    let fixture = Fixture::new();
    let before = fixture.status();
    let snapshot = fixture.remove();
    assert!(!fixture.worktree.exists());
    assert_eq!(
        fixture.restore(&snapshot),
        Ok(Restored {
            path: fixture.worktree.clone(),
            branch: Some("feature".into()),
            note: None,
        })
    );
    assert_eq!(fixture.status(), before);
    let text = |name: &str| std::fs::read_to_string(fixture.worktree.join(name)).unwrap();
    assert_eq!(text("kept"), "three\n");
    assert_eq!(text("new/file"), "new\n");
    // It is there now, so asking again changes nothing.
    std::fs::write(fixture.worktree.join("kept"), "four\n").unwrap();
    assert!(
        fixture
            .restore(&snapshot)
            .unwrap_err()
            .contains("is a worktree already")
    );
    assert_eq!(text("kept"), "four\n");
}

/// Beside new files, without them and with nothing unsaved at all.
#[test]
fn commits_it_moved_away_from_change_nothing_else_and_can_be_found() {
    let fixture = Fixture::new();
    let ask = |arguments: &[&str]| {
        read(&fixture.repository, arguments, &CancellationToken::new()).unwrap()
    };
    let moved_away_from = ["one", "two"].map(|message| {
        git(
            &fixture.repository,
            &["commit", "-q", "--allow-empty", "-m", message],
        );
        let commit = ask(&["rev-parse", "HEAD"]);
        git(&fixture.repository, &["reset", "-q", "--hard", "HEAD~1"]);
        commit
    });
    let change: [&dyn Fn(); 3] = [
        &|| {},
        &|| std::fs::remove_dir_all(fixture.worktree.join("new")).unwrap(),
        &|| git(&fixture.worktree, &["reset", "-q", "--hard"]),
    ];
    for change in change {
        change();
        let before = fixture.status();
        let snapshot = fixture.remove_keeping(&moved_away_from);
        let restored = fixture.restore(&snapshot).unwrap();
        assert_eq!(restored.branch.as_deref(), Some("feature"));
        assert_eq!(fixture.status(), before);
        let kept = format!("{snapshot}^2^@");
        let note = restored.note.unwrap();
        assert!(note.contains(&format!("log '{kept}' --not HEAD")), "{note}");
        let listed = read(
            &fixture.worktree,
            &["log", "--format=%H", &kept, "--not", "HEAD"],
            &CancellationToken::new(),
        )
        .unwrap();
        let mut listed = listed.lines().collect::<Vec<_>>();
        listed.sort_unstable();
        let mut expected = moved_away_from.each_ref().map(String::as_str);
        expected.sort_unstable();
        assert_eq!(listed, expected);
    }
}

/// Repositories set up new worktrees from this hook, and what it makes would
/// be in the way of the person's own files.
#[test]
fn a_checkout_hook_and_whitespace_settings_change_nothing() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new();
    std::fs::write(fixture.worktree.join("kept"), "trailing  \n\n\n").unwrap();
    git(&fixture.worktree, &["add", "kept"]);
    std::fs::write(fixture.worktree.join("kept"), "three\n").unwrap();
    let before = fixture.status();
    let snapshot = fixture.remove();
    let hook = fixture.repository.join(".git/hooks/post-checkout");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(
        &hook,
        "#!/bin/sh\nmkdir -p new; echo hook >new/file; echo hook >kept; exit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    git(&fixture.repository, &["config", "apply.whitespace", "fix"]);
    // Git from 2.54 also runs hooks set this way.
    let configured = "echo hook >kept";
    git(
        &fixture.repository,
        &["config", "hook.setup.command", configured],
    );
    git(
        &fixture.repository,
        &["config", "hook.setup.event", "post-checkout"],
    );
    fixture.restore(&snapshot).unwrap();
    assert_eq!(fixture.status(), before);
    assert_eq!(
        std::fs::read_to_string(fixture.worktree.join("new/file")).unwrap(),
        "new\n"
    );
}

/// The snapshot's commits stay whole, but its new file can't be read, so only
/// the changes could come back.
#[test]
fn a_restore_that_fails_halfway_leaves_nothing_and_can_be_tried_again() {
    let fixture = Fixture::new();
    let before = fixture.status();
    let snapshot = fixture.remove();
    let blob = read(
        &fixture.repository,
        &["rev-parse", &format!("{snapshot}^3:new/file")],
        &CancellationToken::new(),
    )
    .unwrap();
    let object = fixture
        .repository
        .join(".git/objects")
        .join(&blob[..2])
        .join(&blob[2..]);
    let aside = fixture.repository.join("aside");
    std::fs::rename(&object, &aside).unwrap();
    for _ in 0..2 {
        let error = fixture.restore(&snapshot).unwrap_err();
        assert!(error.contains("Nothing was restored"), "{error}");
        assert!(error.contains(&snapshot), "{error}");
        assert!(!fixture.worktree.exists());
    }
    std::fs::rename(&aside, &object).unwrap();
    fixture.restore(&snapshot).unwrap();
    assert_eq!(fixture.status(), before);
}

/// Nobody finds the worktree without its work, and what someone puts in its
/// place meanwhile stays.
#[test]
fn a_worktree_is_only_there_once_it_is_whole() {
    let fixture = Fixture::new();
    let path = &fixture.worktree;
    let snapshot = fixture.remove();
    fixture
        .make_whole(|folder| {
            assert!(folder.join(".git").exists() && !path.exists());
            // Asking again meanwhile, or a look at what was left, changes nothing.
            let error = fixture.restore(&snapshot).unwrap_err();
            assert!(error.contains("right now"), "{error}");
            std::fs::write(folder.join("whole"), "").map_err(|error| error.to_string())
        })
        .unwrap();
    assert!(path.join("whole").exists());
    fixture.discard();
    fixture
        .make_whole(|_| {
            std::fs::create_dir(path).unwrap();
            std::fs::write(path.join("mine"), "").map_err(|error| error.to_string())
        })
        .unwrap_err();
    assert!(path.join("mine").exists() && !path.join(".git").exists());
    // It isn't taken for the worktree, and nothing holds the branch.
    let error = fixture.restore(&snapshot).unwrap_err();
    assert!(error.contains("Move it away"), "{error}");
    std::fs::remove_dir_all(path).unwrap();
    fixture.restore(&snapshot).unwrap();
    assert!(path.join("new/file").exists());
}

#[test]
fn what_takes_its_place_meanwhile_is_not_replaced() {
    let fixture = Fixture::new();
    let path = &fixture.worktree;
    let before = fixture.status();
    let snapshot = fixture.remove();
    let other = fixture.repository.with_file_name("other");
    std::fs::create_dir(&other).unwrap();
    fixture
        .make_whole(|_| std::fs::write(path, "mine").map_err(|error| error.to_string()))
        .unwrap_err();
    assert_eq!(std::fs::read_to_string(path).unwrap(), "mine");
    std::fs::remove_file(path).unwrap();
    fixture
        .make_whole(|_| std::os::unix::fs::symlink(&other, path).map_err(|error| error.to_string()))
        .unwrap_err();
    assert_eq!(std::fs::read_link(path).unwrap(), other);
    assert!(std::fs::read_dir(&other).unwrap().next().is_none());
    std::fs::remove_file(path).unwrap();
    // Nothing is lost with an empty folder.
    fixture
        .make_whole(|_| std::fs::create_dir(path).map_err(|error| error.to_string()))
        .unwrap();
    assert!(path.join(".git").exists());
    fixture.discard();
    fixture.restore(&snapshot).unwrap();
    assert_eq!(fixture.status(), before);
    fixture.assert_tidy();
}

/// What a killed daemon leaves is a record that nobody holds, which is also
/// what unwinding leaves.
#[test]
fn a_restore_that_was_cut_short_can_be_done_again_from_the_same_snapshot() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Killed {
        BeforeGit,
        AfterGit,
        BetweenFiles,
        AfterFiles,
    }
    // Another test's Git would briefly inherit the lock of a restore cut short.
    let test = std::thread::current();
    let Some(_git) = crate::repository::isolated_git_test(test.name().unwrap()) else {
        return;
    };
    let fixture = Fixture::new();
    let path = &fixture.worktree;
    let before = fixture.status();
    let snapshot = fixture.remove();
    let cancellation = CancellationToken::new();
    let from = origin(&fixture.repository, &snapshot, &cancellation).unwrap();
    for killed in [
        Killed::BeforeGit,
        Killed::AfterGit,
        Killed::BetweenFiles,
        Killed::AfterFiles,
    ] {
        let die_if = |now: bool| {
            if now {
                std::panic::resume_unwind(Box::new("killed"));
            }
        };
        let restoring = std::panic::AssertUnwindSafe(|| {
            crate::worktree_cleanup::make_whole(
                &fixture.repository,
                path,
                |lock| {
                    die_if(killed == Killed::BeforeGit);
                    fixture.add(lock);
                    die_if(killed == Killed::AfterGit);
                    Ok(())
                },
                |folder| {
                    if killed == Killed::BetweenFiles {
                        std::fs::write(folder.join("kept"), "tw").unwrap();
                        die_if(true);
                    }
                    populate(folder, &from, &snapshot, &cancellation).unwrap();
                    die_if(true);
                    Ok(())
                },
            )
        });
        std::panic::catch_unwind(restoring).unwrap_err();
        // Nobody takes it for the worktree, which holds none of its files.
        assert!(!path.join("kept").exists(), "{killed:?}");
        assert!(!path.join("new").exists(), "{killed:?}");

        let restored = fixture.restore(&snapshot);
        assert!(restored.is_ok(), "{killed:?}: {restored:?}");
        assert_eq!(fixture.status(), before, "{killed:?}");
        assert_eq!(
            std::fs::read_to_string(path.join("new/file")).unwrap(),
            "new\n"
        );
        fixture.assert_tidy();
        fixture.discard();
    }
}

/// Git fetches a submodule only when asked to. Which of its commits the
/// worktree was on, and was about to be, comes back.
#[test]
fn the_commits_of_submodules_come_back() {
    let fixture = Fixture::new();
    let point = || {
        let head = read(
            &fixture.worktree,
            &["rev-parse", "HEAD"],
            &CancellationToken::new(),
        )
        .unwrap();
        git(
            &fixture.worktree,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{head},sub"),
            ],
        );
    };
    std::fs::write(
        fixture.worktree.join(".gitmodules"),
        "[submodule \"sub\"]\n\tpath = sub\n\turl = ./sub\n",
    )
    .unwrap();
    git(&fixture.worktree, &["add", ".gitmodules"]);
    point();
    git(&fixture.worktree, &["commit", "-q", "-m", "A submodule"]);
    point();
    std::fs::create_dir(fixture.worktree.join("sub")).unwrap();
    git(
        &fixture.repository,
        &["config", "submodule.recurse", "true"],
    );
    let before = fixture.status();
    assert!(before.contains(" 160000 160000 160000 "), "{before}");
    let snapshot = fixture.remove();
    fixture.restore(&snapshot).unwrap();
    assert_eq!(fixture.status(), before);
    let sub = fixture.worktree.join("sub");
    assert!(std::fs::read_dir(sub).unwrap().next().is_none());
}

/// A snapshot holds what Git tracks or would add. Files it ignores are only
/// named before a deletion, so a restore must not depend on them.
#[test]
fn ignored_files_come_back_if_they_were_added() {
    let fixture = Fixture::new();
    let path = |name: &str| fixture.worktree.join(name);
    std::fs::write(path(".gitignore"), "*.log\n/notes\n").unwrap();
    git(&fixture.worktree, &["add", ".gitignore"]);
    git(
        &fixture.worktree,
        &["commit", "-q", "-m", "Ignore", "--", ".gitignore"],
    );
    std::fs::write(path("added.log"), "added\n").unwrap();
    git(&fixture.worktree, &["add", "-f", "added.log"]);
    std::fs::write(path("other.log"), "other\n").unwrap();
    // This one the commit ignores, but no longer the worktree.
    std::fs::write(path(".gitignore"), "*.log\n").unwrap();
    std::fs::write(path("notes"), "notes\n").unwrap();
    let before = fixture.status();
    assert!(before.contains("? notes"), "{before}");
    let snapshot = fixture.remove();
    fixture.restore(&snapshot).unwrap();
    assert_eq!(fixture.status(), before);
    let text = |name: &str| std::fs::read_to_string(path(name)).unwrap();
    assert_eq!(text("added.log"), "added\n");
    assert_eq!(text("notes"), "notes\n");
    assert!(!path("other.log").exists());
}

/// Its files take their place by a rename, which only works within a disk.
#[test]
fn a_worktree_on_another_disk_than_its_repository_comes_back() {
    use std::os::unix::fs::MetadataExt;
    let device = |path: &Path| path.metadata().unwrap().dev();
    let directory = tempfile::tempdir().unwrap();
    let Some(disk) = ["/dev/shm", "/var/tmp"]
        .into_iter()
        .filter_map(|place| tempfile::tempdir_in(place).ok())
        .find(|disk| device(disk.path()) != device(directory.path()))
    else {
        eprintln!("skipped: every folder for temporary files is on one disk");
        return;
    };
    let worktree = disk.path().canonicalize().unwrap().join("feature tree");
    let fixture = Fixture::at(directory, worktree);
    let before = fixture.status();
    let snapshot = fixture.remove();
    fixture.restore(&snapshot).unwrap();
    assert_eq!(fixture.status(), before);
    assert_eq!(
        std::fs::read_to_string(fixture.worktree.join("new/file")).unwrap(),
        "new\n"
    );
    fixture.assert_tidy();
}

/// Nothing will ever take back a lock whose record is gone.
#[test]
fn a_lock_nobody_holds_is_left_to_the_person() {
    let fixture = Fixture::new();
    let snapshot = fixture.remove();
    let git = |arguments: &[&str]| git(&fixture.repository, arguments);
    for doing in ["restoring", "deleting"] {
        let reason =
            format!("cagents is {doing} this worktree (6f1c1f0e-3a53-4d0c-9d5e-0d6c3f1b2a47)");
        git(&["worktree", "add", "-q", "../feature tree", "feature"]);
        git(&["worktree", "lock", "--reason", &reason, "../feature tree"]);
        // Git wouldn't move it before it is unlocked.
        let error = fixture.restore(&snapshot).unwrap_err();
        let (unlock, away) = (
            error.find("worktree unlock -- "),
            error.find("worktree move -- "),
        );
        assert!(unlock.is_some() && unlock < away, "{error}");
        assert!(!error.contains("remove --force"), "{error}");
        std::fs::remove_dir_all(&fixture.worktree).unwrap();
        let error = fixture.restore(&snapshot).unwrap_err();
        assert!(error.contains("worktree unlock -- "), "{error}");
        assert!(!error.contains("right now"), "{error}");
        git(&["worktree", "unlock", "../feature tree"]);
        let error = fixture.restore(&snapshot).unwrap_err();
        let (disk, remove) = (
            error.find("connect the disk first"),
            error.find("worktree remove -- "),
        );
        assert!(disk.is_some() && disk < remove, "{error}");
        git(&["worktree", "remove", "../feature tree"]);
    }
    fixture.restore(&snapshot).unwrap();
}

/// What is in a later worktree is in no snapshot.
#[test]
fn a_later_worktree_is_moved_away_with_its_work() {
    for locked in [false, true] {
        let fixture = Fixture::new();
        let snapshot = fixture.remove();
        let git = |arguments: &[&str]| git(&fixture.repository, arguments);
        git(&["worktree", "add", "-q", "../feature tree", "feature"]);
        std::fs::write(fixture.worktree.join("later"), "only staged\n").unwrap();
        git(&["-C", "../feature tree", "add", "later"]);
        if locked {
            git(&["worktree", "lock", "../feature tree"]);
        }
        let error = fixture.restore(&snapshot).unwrap_err();
        assert!(!error.contains("worktree remove"), "{error}");
        let commands = error
            .split('`')
            .filter(|part| part.starts_with("git ") && part.contains(" worktree "))
            .collect::<Vec<_>>();
        assert_eq!(commands.len(), 1 + usize::from(locked), "{error}");
        for command in commands {
            let command = command.replace("NEW-PATH", "../moved");
            let done = std::process::Command::new("sh")
                .args(["-c", &command])
                .current_dir(&fixture.repository)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .status()
                .unwrap();
            assert!(done.success(), "{command}");
        }
        let moved = fixture.repository.with_file_name("moved");
        assert_eq!(
            std::fs::read_to_string(moved.join("later")).unwrap(),
            "only staged\n"
        );
        fixture.restore(&snapshot).unwrap();
    }
}

/// The person must not be told to unlock or remove what only the record can
/// put back, with files in it that no snapshot keeps.
#[test]
fn a_deletion_cagents_has_yet_to_undo_is_finished_first() {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    let fixture = Fixture::new();
    let snapshot = fixture.remove();
    let git = |arguments: &[&str]| git(&fixture.repository, arguments);
    git(&["worktree", "add", "-q", "../feature tree", "feature"]);
    std::fs::write(fixture.worktree.join(".env"), "mine").unwrap();
    let id = "6f1c1f0e-3a53-4d0c-9d5e-0d6c3f1b2a48";
    let reason = format!("cagents is deleting this worktree ({id})");
    git(&["worktree", "lock", "--reason", &reason, "../feature tree"]);
    // As a daemon leaves it that was killed once the folder was set aside.
    let common = fixture.repository.join(".git");
    let admin = common.join("worktrees").join("feature-tree");
    let metadata = std::fs::metadata(&admin).unwrap();
    let made = metadata
        .created()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|time| (time.as_secs(), time.subsec_nanos()));
    let record = serde_json::json!({
        "version": 1,
        "path": fixture.worktree.as_os_str().as_bytes(),
        "admin": admin.as_os_str().as_bytes(),
        "made": { "inode": metadata.ino(), "at": made },
        "locks": [],
    });
    let records = common.join("cagents/removals");
    std::fs::create_dir_all(&records).unwrap();
    std::fs::write(records.join(id), format!("{record}\n")).unwrap();
    let hidden = format!(".cagents-deleted-{}", id.replace('-', ""));
    let aside = fixture.worktree.with_file_name(&hidden);
    // The disk it is on isn't there.
    let elsewhere = common.join("elsewhere");
    std::fs::rename(&fixture.worktree, &elsewhere).unwrap();
    let error = fixture.restore(&snapshot).unwrap_err();
    assert!(error.contains("still has to finish"), "{error}");
    assert!(error.contains(&hidden), "{error}");
    // Those commands are for a folder that is gone for good alone.
    let (deleted, unlock) = (
        error.find("If you deleted that folder"),
        error.find("worktree unlock"),
    );
    assert!(deleted.is_some() && deleted < unlock, "{error}");
    // What only the record holds is looked for once it is unlocked.
    assert!(!error.contains("worktree remove"), "{error}");
    // Now it is, and asking again doesn't wait for the next regular try.
    std::fs::rename(&elsewhere, &aside).unwrap();
    let error = fixture.restore(&snapshot).unwrap_err();
    assert!(error.contains("is a worktree already"), "{error}");
    assert!(!error.contains("worktree unlock"), "{error}");
    assert_eq!(
        std::fs::read_to_string(fixture.worktree.join(".env")).unwrap(),
        "mine"
    );
    assert!(!admin.join("locked").exists() && !records.join(id).exists());
}

#[test]
fn a_worktree_that_is_back_but_not_finished_names_a_next_step() {
    let fixture = Fixture::new();
    let snapshot = fixture.remove();
    let git = |arguments: &[&str]| git(&fixture.repository, arguments);
    let id = "6f1c1f0e-3a53-4d0c-9d5e-0d6c3f1b2a49";
    let reason = format!("cagents is deleting this worktree ({id})");
    git(&["worktree", "add", "-q", "../feature tree", "feature"]);
    git(&["worktree", "lock", "--reason", &reason, "../feature tree"]);
    let records = fixture.repository.join(".git/cagents/removals");
    std::fs::create_dir_all(&records).unwrap();
    std::fs::write(records.join(id), "damaged").unwrap();
    let error = fixture.restore(&snapshot).unwrap_err();
    assert!(error.contains("is a worktree already"), "{error}");
    // Trying again can't mend the record, but this ends it.
    assert!(error.contains("Nothing was lost"), "{error}");
    assert!(error.contains("worktree unlock"), "{error}");
    git(&["worktree", "unlock", "../feature tree"]);
    let error = fixture.restore(&snapshot).unwrap_err();
    assert!(!error.contains("still has to finish"), "{error}");
}

#[test]
fn a_folder_that_cannot_go_back_is_said_to_be_safe() {
    let fixture = Fixture::new();
    let snapshot = fixture.remove();
    let git = |arguments: &[&str]| git(&fixture.repository, arguments);
    let id = "6f1c1f0e-3a53-4d0c-9d5e-0d6c3f1b2a4b";
    let reason = format!("cagents is deleting this worktree ({id})");
    git(&["worktree", "add", "-q", "../feature tree", "feature"]);
    git(&["worktree", "lock", "--reason", &reason, "../feature tree"]);
    let records = fixture.repository.join(".git/cagents/removals");
    std::fs::create_dir_all(&records).unwrap();
    let hidden = format!(".cagents-deleted-{}", id.replace('-', ""));
    let aside = fixture.worktree.with_file_name(hidden);
    std::fs::rename(&fixture.worktree, &aside).unwrap();
    for (record, said) in [
        ("damaged", "its files are safe in"),
        ("damaged\ndelete\n", "are to be deleted"),
    ] {
        std::fs::write(records.join(id), record).unwrap();
        let error = fixture.restore(&snapshot).unwrap_err();
        assert!(error.contains(said), "{error}");
        let back = format!(
            "`mv -- {} {}`",
            crate::process::shell_quote(aside.to_str().unwrap()),
            crate::process::shell_quote(fixture.worktree.to_str().unwrap())
        );
        assert!(error.contains(&back), "{error}");
        assert!(error.contains("worktree unlock"), "{error}");
        assert!(!error.contains("If you deleted"), "{error}");
        assert!(aside.join("kept").exists());
    }
    // One that was being made may lack files, which are in the snapshot.
    git(&["worktree", "unlock", "../feature tree"]);
    let making = format!("cagents is restoring this worktree ({id})");
    git(&["worktree", "lock", "--reason", &making, "../feature tree"]);
    let error = fixture.restore(&snapshot).unwrap_err();
    assert!(error.contains("still in the snapshot"), "{error}");
    assert!(error.ends_with("try again"), "{error}");
    assert!(
        !error.contains("safe") && !error.contains("mv --"),
        "{error}"
    );
    std::fs::rename(&aside, &fixture.worktree).unwrap();
    git(&["worktree", "unlock", "../feature tree"]);
    let error = fixture.restore(&snapshot).unwrap_err();
    assert!(error.contains("is a worktree already"), "{error}");
    assert!(!error.contains("still has to finish"), "{error}");
}

#[test]
fn a_worktree_is_made_only_where_it_was() {
    let fixture = Fixture::new();
    let free = |path: &Path| {
        ensure_free(
            &fixture.repository,
            path,
            "refs/cagents/snapshots/1-abc",
            &CancellationToken::new(),
        )
    };
    let root = fixture.repository.parent().unwrap();
    assert_eq!(free(&root.join("gone/below")), Ok(()));
    let refused = |path: &Path, reason: &str| {
        let error = free(path).unwrap_err();
        assert!(error.contains(reason), "{error}");
    };
    refused(
        &fixture.repository.join(".git/hooks/x"),
        "no worktree belongs",
    );
    refused(&root.join("a\u{1b}[2J"), "no worktree belongs");
    std::os::unix::fs::symlink(&fixture.repository, root.join("link")).unwrap();
    refused(&root.join("link/x"), "now leads to");
    refused(&root.join("project/../x"), "now leads to");
    std::fs::create_dir(root.join("other")).unwrap();
    refused(&root.join("other"), "exists already");
    refused(&fixture.worktree, "is a worktree already");
    std::fs::rename(&fixture.worktree, root.join("moved")).unwrap();
    refused(&fixture.worktree, "git worktree repair");
}

/// The snapshot is of the worktree before it, so whoever does what the refusal
/// says must still have what was staged in the later one.
#[test]
fn work_staged_in_a_later_worktree_whose_folder_is_gone_is_brought_back() {
    for locked in [false, true] {
        let fixture = Fixture::new();
        let snapshot = fixture.remove();
        let git = |arguments: &[&str]| git(&fixture.repository, arguments);
        git(&["worktree", "add", "-q", "../feature tree", "feature"]);
        std::fs::write(fixture.worktree.join("later"), "only staged\n").unwrap();
        git(&["-C", "../feature tree", "add", "later"]);
        std::fs::remove_dir_all(&fixture.worktree).unwrap();
        let follow = |refusal: &str, start: &str| {
            let command = refusal
                .lines()
                .find(|line| line.starts_with(start))
                .unwrap_or_else(|| panic!("no {start}: {refusal}"));
            let done = std::process::Command::new("sh")
                .args(["-c", command])
                .current_dir(&fixture.repository)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .status()
                .unwrap();
            assert!(done.success(), "{command}");
        };
        if locked {
            git(&["worktree", "lock", "../feature tree"]);
            let error = fixture.restore(&snapshot).unwrap_err();
            assert!(!error.contains("worktree remove"), "{error}");
            follow(&error, "git worktree unlock ");
        }
        let error = fixture.restore(&snapshot).unwrap_err();
        assert!(error.contains("still keeps staged changes"), "{error}");
        assert!(error.contains(&snapshot), "{error}");
        follow(&error, "mkdir -p ");
        assert_eq!(
            std::fs::read_to_string(fixture.worktree.join("later")).unwrap(),
            "only staged\n"
        );
        assert!(fixture.status().contains("later"));
    }
}

#[test]
fn a_branch_that_went_too_is_made_again() {
    let fixture = Fixture::new();
    let snapshot = fixture.remove();
    git(&fixture.repository, &["branch", "-q", "-D", "feature"]);
    // A branch below one of its name is another branch.
    git(&fixture.repository, &["branch", "-q", "feature/more"]);
    git(&fixture.repository, &["branch", "-q", "-D", "feature/more"]);
    let restored = fixture.restore(&snapshot).unwrap();
    assert_eq!(restored.branch.as_deref(), Some("feature"));
}

#[test]
fn a_branch_that_moved_or_is_in_use_is_left_alone() {
    let fixture = Fixture::new();
    let snapshot = fixture.remove();
    git(&fixture.repository, &["checkout", "-q", "feature"]);
    let restored = fixture.restore(&snapshot).unwrap();
    assert_eq!(restored.branch, None);
    assert!(restored.note.unwrap().contains("is checked out in"));

    let snapshot = fixture.remove();
    git(
        &fixture.repository,
        &["commit", "-q", "--allow-empty", "-m", "Go on"],
    );
    git(&fixture.repository, &["checkout", "-q", "main"]);
    // The second snapshot was taken on no branch.
    let restored = fixture.restore(&snapshot).unwrap();
    assert_eq!((restored.branch, restored.note), (None, None));
}

#[test]
fn a_moved_branch_leaves_the_worktree_on_its_own_commit() {
    let fixture = Fixture::new();
    let snapshot = fixture.remove();
    git(&fixture.repository, &["checkout", "-q", "feature"]);
    git(
        &fixture.repository,
        &["commit", "-q", "--allow-empty", "-m", "Go on"],
    );
    git(&fixture.repository, &["checkout", "-q", "main"]);
    let restored = fixture.restore(&snapshot).unwrap();
    assert_eq!(restored.branch, None);
    assert!(restored.note.unwrap().contains("has moved on"));
    assert_eq!(
        std::fs::read_to_string(fixture.worktree.join("kept")).unwrap(),
        "three\n"
    );
}

#[test]
fn only_a_snapshot_is_restored() {
    let fixture = Fixture::new();
    for name in [
        "HEAD",
        "refs/heads/main",
        "--all",
        "refs/cagents/snapshots/",
        "refs/cagents/snapshots/1-..",
        "refs/cagents/snapshots/x-abc",
        "refs/cagents/finished/x-abc",
        "refs/cagents/other/1-abc",
    ] {
        let error = fixture.restore(name).unwrap_err();
        assert!(error.contains("is not the name of a snapshot"), "{error}");
    }
    git(
        &fixture.repository,
        &["update-ref", "refs/cagents/snapshots/1-abc", "HEAD"],
    );
    assert!(
        fixture
            .restore("refs/cagents/snapshots/1-abc")
            .unwrap_err()
            .contains("doesn't say which worktree")
    );
}

#[test]
fn an_origin_is_read_only_from_what_a_removal_writes() {
    let origin = |path: &str, branch: &str| {
        parse_origin(&format!(
            "abcdef0123 parent\0WIP on {branch}: abcdef\0{path}\n"
        ))
    };
    assert_eq!(
        origin("/project/tree", "fix/login"),
        Some(Origin {
            path: "/project/tree".into(),
            branch: Some("fix/login".into()),
            head: "abcdef0123".into(),
        })
    );
    assert_eq!(origin("/tree", "(no branch)").unwrap().branch, None);
    assert_eq!(origin("tree", "main"), None);
    assert_eq!(origin("/tr\u{fffd}ee", "main"), None);
    assert_eq!(origin("", "main"), None);
    assert_eq!(parse_origin("abc\0WIP on main: def\0/tree"), None);
}
