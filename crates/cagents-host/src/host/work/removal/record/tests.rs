use super::*;
use crate::{
    host::work::{holders::tests::git, removal::analysis},
    work::Restore,
    worktree_content::Request,
};
use std::{ffi::OsStr, os::unix::ffi::OsStrExt, path::PathBuf};

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

struct Fixture {
    _directory: tempfile::TempDir,
    repository: PathBuf,
    worktree: PathBuf,
}

impl Fixture {
    /// A clean worktree on `feature`.
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let repository = root.join("project");
        std::fs::create_dir(&repository).unwrap();
        git(&repository, &["init", "-q", "-b", "main"]);
        std::fs::write(repository.join("kept"), "one\n").unwrap();
        git(&repository, &["add", "."]);
        git(&repository, &["commit", "-q", "-m", "Begin"]);
        git(
            &repository,
            &["worktree", "add", "-q", "-b", "feature", "../feature"],
        );
        Self {
            _directory: directory,
            repository,
            worktree: root.join("feature"),
        }
    }

    /// Saves the worktree as a removal does, because it is finished or not.
    fn save(&self, finished: bool) -> String {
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
        let save = if finished {
            analysis::snapshot_finished
        } else {
            analysis::snapshot
        };
        save(&request, &token, &[], &cancellation).unwrap().refname
    }

    fn remove(&self) {
        git(&self.repository, &["worktree", "remove", "../feature"]);
    }

    fn restore(&self, snapshot: &str) {
        let request = Restore {
            project: self.repository.clone(),
            snapshot: snapshot.to_owned(),
        };
        restore::restore(&request, &CancellationToken::new()).unwrap();
    }

    /// What is told of by a time so much later.
    fn told_after(&self, passed: Duration) -> Vec<FinishedDeletion> {
        news(
            &self.repository,
            SystemTime::now() + passed,
            &CancellationToken::new(),
        )
        .unwrap()
    }

    fn told(&self) -> Vec<String> {
        self.told_after(Duration::ZERO)
            .into_iter()
            .map(|deletion| deletion.snapshot)
            .collect()
    }

    fn deletable(&self) -> Result<(), String> {
        let head = RepositoryService::system("git")
            .list_worktrees(&self.repository, &CancellationToken::new())
            .unwrap()
            .into_iter()
            .find(|worktree| worktree.path == self.worktree)
            .and_then(|worktree| worktree.head_oid);
        ensure_deletable(
            &self.repository,
            &self.worktree,
            head.as_deref(),
            &CancellationToken::new(),
        )
    }
}

#[test]
fn a_finished_worktree_is_told_of_while_it_is_gone() {
    let fixture = Fixture::new();
    // One that a person removed is no news to them.
    let theirs = fixture.save(false);
    fixture.remove();
    assert_eq!(fixture.told(), Vec::<String>::new());
    fixture.restore(&theirs);

    let first = fixture.save(true);
    // Its deletion was cut short, or hasn't got further yet.
    assert_eq!(fixture.told(), Vec::<String>::new());
    fixture.remove();
    assert_eq!(
        fixture.told_after(29 * DAY),
        [FinishedDeletion {
            project: fixture.repository.clone(),
            path: fixture.worktree.clone(),
            branch: Some("feature".into()),
            snapshot: first.clone(),
            at_unix_ms: first
                .strip_prefix(SNAPSHOT_REFS)
                .and_then(|name| name.split_once('-'))
                .unwrap()
                .0
                .parse()
                .unwrap(),
        }]
    );
    assert_eq!(fixture.told_after(31 * DAY), []);

    fixture.restore(&first);
    assert_eq!(fixture.told(), Vec::<String>::new());
    // Only the latest record brings back what was there last.
    let second = fixture.save(true);
    fixture.remove();
    assert_eq!(fixture.told(), [second]);
}

#[test]
fn a_worktree_that_was_brought_back_stays_until_more_is_committed() {
    let fixture = Fixture::new();
    let theirs = fixture.save(false);
    assert_eq!(fixture.deletable(), Ok(()));
    fixture.remove();
    fixture.restore(&theirs);
    assert_eq!(fixture.deletable(), Ok(()));

    let record = fixture.save(true);
    fixture.remove();
    fixture.restore(&record);
    assert!(fixture.deletable().unwrap_err().contains("is back"));
    git(
        &fixture.worktree,
        &["commit", "-q", "--allow-empty", "-m", "More"],
    );
    assert_eq!(fixture.deletable(), Ok(()));
}

#[test]
fn a_worktree_no_snapshot_could_name_stays() {
    let fixture = Fixture::new();
    let cancellation = CancellationToken::new();
    let deletable = |name: &OsStr| {
        let path = fixture.repository.join(name);
        ensure_deletable(&fixture.repository, &path, None, &cancellation).is_ok()
    };
    assert!(deletable("a name with spaces".as_ref()));
    for name in [
        "two\nlines",
        "a tab\t",
        "ends in a space ",
        "not text \u{fffd}",
    ] {
        assert!(!deletable(name.as_ref()), "{name:?}");
    }
    assert!(!deletable(OsStr::from_bytes(b"\xff")));
}
