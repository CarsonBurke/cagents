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
        let root = directory.path().canonicalize().unwrap();
        let repository = root.join("project");
        let worktree = root.join("feature tree");
        std::fs::create_dir(&repository).unwrap();
        git(&repository, &["init", "-q", "-b", "main"]);
        std::fs::write(repository.join("kept"), "one\n").unwrap();
        std::fs::write(repository.join("dropped"), "one\n").unwrap();
        git(&repository, &["add", "."]);
        git(&repository, &["commit", "-q", "-m", "Begin"]);
        git(
            &repository,
            &["worktree", "add", "-q", "-b", "feature", "../feature tree"],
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
        let snapshot = analysis::snapshot(&request, &token, &cancellation).unwrap();
        git(
            &self.repository,
            &["worktree", "remove", "--force", "../feature tree"],
        );
        snapshot.refname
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
/// the changes come back. What the message says to do then works.
#[test]
fn a_half_finished_restore_says_how_to_start_over() {
    let fixture = Fixture::new();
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
    let way_out = start_over(&fixture.repository, &fixture.worktree);
    let error = fixture.restore(&snapshot).unwrap_err();
    assert!(error.contains(&way_out), "{error}");
    std::fs::rename(&aside, &object).unwrap();
    let error = fixture.restore(&snapshot).unwrap_err();
    assert!(error.contains(&way_out), "{error}");

    let command = way_out.split('`').nth(1).unwrap();
    let ran = std::process::Command::new("sh")
        .args(["-c", command])
        .status()
        .unwrap();
    assert!(ran.success(), "{command}");
    fixture.restore(&snapshot).unwrap();
    assert!(fixture.worktree.join("new/file").exists());
}

/// Only a worktree that holds nothing but its commit is taken away again.
#[test]
fn undoing_a_restore_never_removes_what_someone_wrote() {
    let fixture = Fixture::new();
    git(
        &fixture.repository,
        &["config", "status.showUntrackedFiles", "no"],
    );
    std::fs::create_dir_all(fixture.repository.join(".git/info")).unwrap();
    std::fs::write(fixture.repository.join(".git/info/exclude"), "*.log\n").unwrap();
    git(&fixture.worktree, &["reset", "-q", "--hard"]);
    std::fs::remove_dir_all(fixture.worktree.join("new")).unwrap();
    let head = || {
        read(
            &fixture.worktree,
            &["rev-parse", "HEAD"],
            &CancellationToken::new(),
        )
        .unwrap()
    };
    let origin = Origin {
        path: fixture.worktree.clone(),
        branch: None,
        head: head(),
    };
    for name in ["notes", "x.log", "kept"] {
        let path = fixture.worktree.join(name);
        let before = std::fs::read(&path).ok();
        std::fs::write(&path, "mine\n").unwrap();
        assert!(undo(&fixture.repository, &origin).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"mine\n");
        match before {
            Some(before) => std::fs::write(&path, before).unwrap(),
            None => std::fs::remove_file(&path).unwrap(),
        }
    }
    git(&fixture.worktree, &["checkout", "-q", "--detach"]);
    git(
        &fixture.worktree,
        &["commit", "-q", "--allow-empty", "-m", "Mine"],
    );
    assert!(undo(&fixture.repository, &origin).is_err());
    let committed = Origin {
        head: head(),
        ..origin
    };
    undo(&fixture.repository, &committed).unwrap();
    assert!(!fixture.worktree.exists());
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
    refused(&fixture.worktree, "worktree remove -- ");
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
