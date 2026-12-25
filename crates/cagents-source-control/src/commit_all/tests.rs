use super::*;
use cagents::device_service::repository_change::Failure;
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

/// Commits everything, with Git's commit answered as a device's `answer`, and
/// cancels that `cancelled` before the answer or right after it. `unstaged`
/// is what comes of unstaging, if not what Git makes of it.
fn commit_on_a_device(
    root: &Path,
    answer: Result<String, Failure>,
    cancelled: bool,
    unstaged: Option<&str>,
) -> CommitAll {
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
                if cancelled {
                    cancellation.cancel();
                }
                let committed = crate::device_changed(&request, answer.clone());
                cancellation.cancel();
                return committed;
            }
            if let (RepositoryRequest::Unstage(_), Some(error)) = (&request, unstaged) {
                return Err(error.into());
            }
            crate::run(request, &service(), None, asked).map_err(|error| error.to_string())
        },
    )
}

/// A device's refusal means that nothing was committed. Without its answer
/// the commit may still be running, whether or not it was cancelled, and even
/// if that comes as the answer is lost.
#[test]
fn a_devices_commit_is_unstaged_unless_it_may_still_run() {
    let directory = changed();
    let root = directory.path();
    let lost = "The device stopped answering.";
    for cancelled in [true, false] {
        let refused = Err(Failure::Failed("It was cancelled before it began.".into()));
        assert!(matches!(
            commit_on_a_device(root, refused, cancelled, None),
            CommitAll::Ran(Err(_))
        ));
        assert_eq!(staged(root), "");

        for unanswered in [Err(Failure::Unknown(lost.into())), Ok("{".into())] {
            assert!(matches!(
                commit_on_a_device(root, unanswered, cancelled, None),
                CommitAll::Ran(Ok(CommitOutcome::OutcomeUnknown { .. }))
            ));
            assert_eq!(staged(root), "new.txt\n");
            git(root, &["reset", "-q"]);
        }
    }
}

/// As when the link is gone by the time the commit is cancelled.
#[test]
fn a_commit_whose_files_stay_staged_says_so() {
    let directory = changed();
    let root = directory.path();
    let cancelled = Err(Failure::Failed("It was cancelled before it began.".into()));
    assert!(matches!(
        commit_on_a_device(root, cancelled, true, Some("The device is offline.")),
        CommitAll::LeftStaged(Err(_))
    ));
    assert_eq!(staged(root), "new.txt\n");
}
