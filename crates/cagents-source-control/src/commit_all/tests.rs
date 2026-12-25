use super::*;
use cagents::repository::test_fixture::git::{git, git_output, service};
use cagents::repository::{HeadState, RepoPath};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

/// A repository with one commit, a changed file and a new one.
fn changed() -> tempfile::TempDir {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    git(root, &["init", "-b", "main"]);
    fs::write(root.join("old.txt"), "original\n").unwrap();
    git(root, &["add", "old.txt"]);
    git(root, &["commit", "-m", "original"]);
    fs::write(root.join("old.txt"), "changed\n").unwrap();
    fs::write(root.join("new.txt"), "new\n").unwrap();
    directory
}

fn commit(root: &Path, cancellation: &CancellationToken) -> CommitAll {
    commit_shown(root, None, cancellation)
}

fn commit_shown(
    root: &Path,
    shown: Option<ShownCheckout>,
    cancellation: &CancellationToken,
) -> CommitAll {
    let path = |path| RepoPath::parse(path).unwrap();
    commit_all(
        root.to_owned(),
        "Change both".into(),
        vec![
            PathSelection {
                path: path("old.txt"),
                old_path: None,
            },
            PathSelection {
                path: path("new.txt"),
                old_path: None,
            },
        ],
        shown,
        cancellation,
        |request, cancellation| {
            crate::run(request, &service(), None, cancellation).map_err(|error| error.to_string())
        },
    )
}

fn staged(root: &Path) -> String {
    String::from_utf8(git_output(root, &["diff", "--cached", "--name-only"])).unwrap()
}

fn commits(root: &Path) -> usize {
    git_output(root, &["log", "--format=%H"])
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .count()
}

#[test]
fn every_change_is_committed() {
    let directory = changed();
    let root = directory.path();
    let outcome = commit(root, &CancellationToken::default());
    assert!(matches!(
        outcome,
        CommitAll::Ran(Ok(CommitOutcome::Created { .. }))
    ));
    assert_eq!(commits(root), 2);
    assert!(git_output(root, &["status", "--porcelain"]).is_empty());
}

/// Staging one file chooses what to commit, even when the click came after
/// the list was read or the staging happened in a terminal.
#[test]
fn a_file_staged_meanwhile_is_a_choice_it_keeps() {
    let directory = changed();
    let root = directory.path();
    git(root, &["add", "new.txt"]);
    let outcome = commit(root, &CancellationToken::default());
    assert!(matches!(outcome, CommitAll::Refused(_)));
    assert_eq!(commits(root), 1);
    assert_eq!(staged(root), "new.txt\n");
}

/// The files a refused commit staged would otherwise be what the next one
/// takes, without the fix the hook asked for.
#[test]
fn a_refused_commit_leaves_nothing_staged() {
    let directory = changed();
    let root = directory.path();
    let hook = root.join(".git/hooks/pre-commit");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    fs::write(&hook, "#!/bin/sh\necho no >&2\nexit 1\n").unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    let outcome = commit(root, &CancellationToken::default());
    assert!(matches!(
        outcome,
        CommitAll::Ran(Ok(CommitOutcome::NotCreated { .. }))
    ));
    assert_eq!(commits(root), 1);
    assert_eq!(staged(root), "");
    assert_eq!(
        fs::read_to_string(root.join("old.txt")).unwrap(),
        "changed\n"
    );
    assert!(root.join("new.txt").exists());
}

/// An agent can switch the branch between the click and the commit, whose
/// files are the same on both.
#[test]
fn a_branch_switched_meanwhile_gets_no_commit() {
    let directory = changed();
    let root = directory.path();
    let shown = ShownCheckout {
        head: HeadState::Branch {
            name: "main".into(),
            oid: String::from_utf8(git_output(root, &["rev-parse", "HEAD"]))
                .unwrap()
                .trim()
                .into(),
        },
        operation: None,
    };
    git(root, &["switch", "-c", "agent"]);
    let outcome = commit_shown(root, Some(shown), &CancellationToken::default());
    assert!(matches!(
        outcome,
        CommitAll::Ran(Ok(CommitOutcome::NotCreated { .. }))
    ));
    assert_eq!(commits(root), 1);
    assert_eq!(staged(root), "");
}

/// Commits everything, cancelled as Git is asked to commit, which is answered
/// with `committed`.
fn commit_cancelled(root: &Path, committed: Result<CommitOutcome, String>) -> CommitAll {
    let cancellation = CancellationToken::default();
    commit_all(
        root.to_owned(),
        "Change both".into(),
        vec![PathSelection {
            path: RepoPath::parse("new.txt").unwrap(),
            old_path: None,
        }],
        None,
        &cancellation,
        |request, asked| {
            if matches!(request, RepositoryRequest::Commit { .. }) {
                cancellation.cancel();
                return committed.clone().map(RepositoryReply::Commit);
            }
            crate::run(request, &service(), None, asked).map_err(|error| error.to_string())
        },
    )
}

/// Wherever the worktree is: a device refuses a commit cancelled before it
/// began, but one that stopped answering may still be committing.
#[test]
fn a_cancelled_commit_is_unstaged_unless_it_may_still_run() {
    let directory = changed();
    let root = directory.path();
    commit_cancelled(root, Err("It was cancelled before it began.".into()));
    assert_eq!(staged(root), "");

    let lost = CommitOutcome::OutcomeUnknown {
        failure: cagents::repository::MutationFailure::Rejected {
            reason: "The device stopped answering.".into(),
        },
    };
    commit_cancelled(root, Ok(lost));
    assert_eq!(staged(root), "new.txt\n");
}
