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
    commit_paths(root, ["old.txt", "new.txt"], shown, cancellation)
}

fn commit_paths(
    root: &Path,
    paths: [&str; 2],
    shown: Option<ShownCheckout>,
    cancellation: &CancellationToken,
) -> CommitAll {
    commit_all(
        root.to_owned(),
        "Change both".into(),
        paths
            .map(|path| PathSelection::new(RepoPath::parse(path).unwrap()))
            .into(),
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

/// Git stages the file inside a sparse checkout before it refuses the new one
/// outside, which would leave the next commit with only the first.
#[test]
fn a_file_git_will_not_stage_leaves_nothing_staged() {
    let directory = changed();
    let root = directory.path();
    fs::create_dir(root.join("in")).unwrap();
    fs::write(root.join("in/kept.txt"), "original\n").unwrap();
    git(root, &["add", "in/kept.txt"]);
    git(root, &["commit", "-m", "folder"]);
    git(root, &["sparse-checkout", "set", "in"]);
    fs::write(root.join("in/kept.txt"), "changed\n").unwrap();
    fs::create_dir(root.join("out")).unwrap();
    fs::write(root.join("out/new.txt"), "new\n").unwrap();
    let outcome = commit_paths(
        root,
        ["in/kept.txt", "out/new.txt"],
        None,
        &CancellationToken::default(),
    );
    assert!(matches!(
        outcome,
        CommitAll::NotStaged(Ok(MutationOutcome::OutcomeUnknown { .. }))
    ));
    assert_eq!(commits(root), 2);
    assert_eq!(staged(root), "");
    assert_eq!(
        fs::read_to_string(root.join("in/kept.txt")).unwrap(),
        "changed\n"
    );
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
