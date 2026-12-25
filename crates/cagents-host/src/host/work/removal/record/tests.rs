use super::*;
use crate::{
    host::work::{holders::tests::git, removal::analysis},
    work::Restore,
    worktree_content::Request,
};
use std::{ffi::OsStr, os::unix::ffi::OsStrExt, path::PathBuf, process::Command, time::Duration};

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

    fn settle(&self) {
        settle(&self.repository, &CancellationToken::new()).unwrap();
    }

    /// What Git prints in the repository.
    fn read(&self, arguments: &[&str]) -> String {
        let output = Command::new("git")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
            ])
            .args(arguments)
            .current_dir(&self.repository)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "git {arguments:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    /// The names of the refs below `refs`.
    fn refs(&self, refs: &str) -> Vec<String> {
        self.read(&["for-each-ref", "--format=%(refname)", refs])
            .lines()
            .map(str::to_owned)
            .collect()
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
                .strip_prefix(FINISHED_REFS)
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
    fixture.settle();
    assert_eq!(fixture.refs(FINISHED_REFS), [record]);
    assert!(fixture.deletable().unwrap_err().contains("is back"));
    git(
        &fixture.worktree,
        &["commit", "-q", "--allow-empty", "-m", "More"],
    );
    assert_eq!(fixture.deletable(), Ok(()));
}

/// As when the daemon died before it decided, and the folder was put back.
#[test]
fn a_deletion_that_was_cut_short_neither_strands_its_worktree_nor_is_told_of() {
    let fixture = Fixture::new();
    let record = fixture.save(true);
    assert_eq!(fixture.deletable(), Ok(()));

    // Another daemon may still be at it.
    let lock = fixture.repository.join(".git/worktrees/feature/HEAD.lock");
    std::fs::write(&lock, "").unwrap();
    fixture.settle();
    assert_eq!(fixture.refs(FINISHED_REFS), [record.clone()]);
    std::fs::remove_file(&lock).unwrap();
    // Its folder may be out of the way until it is over.
    let aside = fixture.worktree.with_file_name("aside");
    std::fs::rename(&fixture.worktree, &aside).unwrap();
    fixture.settle();
    assert_eq!(fixture.refs(FINISHED_REFS), [record.clone()]);
    std::fs::rename(&aside, &fixture.worktree).unwrap();

    fixture.settle();
    assert_eq!(fixture.refs(FINISHED_REFS), Vec::<String>::new());
    let kept = record.replace(FINISHED_REFS, SNAPSHOT_REFS);
    assert_eq!(fixture.refs(SNAPSHOT_REFS), [kept.clone()]);
    assert_eq!(fixture.deletable(), Ok(()));
    // A person deletes it, and can still go back to that.
    fixture.remove();
    assert_eq!(fixture.told(), Vec::<String>::new());
    fixture.restore(&kept);
}

#[test]
fn a_record_that_cannot_be_settled_stops_no_other() {
    let fixture = Fixture::new();
    let snapshot = |record: &str| record.replace(FINISHED_REFS, SNAPSHOT_REFS);
    let whole = fixture.save(true);
    let twice = fixture.save(true);
    let taken = fixture.save(true);
    // As left by a try that was cut short after its first half.
    let created = snapshot(&twice);
    git(&fixture.repository, &["update-ref", &created, &twice]);
    // The name of this one stands for something else.
    let other = snapshot(&taken);
    git(
        &fixture.repository,
        &["update-ref", &other, &format!("{taken}^")],
    );
    let held = fixture.read(&["rev-parse", &other]);

    fixture.settle();
    assert_eq!(fixture.refs(FINISHED_REFS), [taken]);
    assert_eq!(
        fixture.refs(SNAPSHOT_REFS),
        [snapshot(&whole), created, other.clone()]
    );
    assert_eq!(fixture.read(&["rev-parse", &other]), held);
}

/// Where the file system says nothing of when a worktree was made, one that
/// is there may be back.
#[test]
fn a_worktree_that_may_be_back_stays() {
    let fixture = Fixture::new();
    let record = fixture.save(true);
    let shown = fixture.read(&["log", "-1", "--format=%B", &record]);
    let (message, _) = shown.split_once("Cagents-Worktree-Id: ").unwrap();
    let commit = fixture.read(&[
        "commit-tree",
        &format!("{record}^{{tree}}"),
        "-p",
        &format!("{record}^1"),
        "-p",
        &format!("{record}^2"),
        "-m",
        message,
    ]);
    git(&fixture.repository, &["update-ref", &record, commit.trim()]);
    fixture.settle();
    assert_eq!(fixture.refs(FINISHED_REFS), [record]);
    assert!(fixture.deletable().unwrap_err().contains("is back"));
}

#[test]
fn a_record_from_while_the_clock_was_ahead_hides_no_later_one() {
    let fixture = Fixture::new();
    let first = fixture.save(true);
    let (_, commit) = first.rsplit_once('-').unwrap();
    let ahead = format!("{FINISHED_REFS}99999999999999-{commit}");
    git(&fixture.repository, &["update-ref", &ahead, &first]);
    git(&fixture.repository, &["update-ref", "-d", &first]);
    fixture.remove();
    assert_eq!(fixture.told(), [ahead.clone()]);

    fixture.restore(&ahead);
    let second = fixture.save(true);
    fixture.remove();
    assert_eq!(fixture.told(), [second]);
}

/// A person's configuration may have Git look for trailers of another form.
#[test]
fn a_record_is_read_whatever_separates_trailers_here() {
    let fixture = Fixture::new();
    git(&fixture.repository, &["config", "trailer.separators", "="]);
    let record = fixture.save(true);
    assert_eq!(fixture.deletable(), Ok(()));
    fixture.remove();
    assert_eq!(fixture.told(), [record.clone()]);
    fixture.restore(&record);
    assert!(fixture.deletable().unwrap_err().contains("is back"));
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
