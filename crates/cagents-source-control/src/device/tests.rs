use super::*;
use cagents::device_service::Operation;

fn git_output(root: &std::path::Path, arguments: &[&str]) -> Vec<u8> {
    let output = std::process::Command::new("git")
        .current_dir(root)
        .args(arguments)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

#[test]
fn a_missing_device_checkout_names_its_path() {
    use cagents::repository::{RepositoryRequest, SnapshotOptions};

    let directory = tempfile::tempdir().unwrap();
    let checkout = directory.path().join("removed-worktree");
    let error = repository(RepositoryRequest::Snapshot {
        worktree: checkout.clone(),
        options: SnapshotOptions::default(),
        previous: None,
        files: false,
    })
    .unwrap_err();
    assert!(error.contains("The device checkout could not be found"));
    assert!(error.contains(checkout.to_string_lossy().as_ref()));
}

#[test]
fn device_discard_keeps_the_checkout_selected_for_the_mutation_lock() {
    use cagents::repository::{DiscardRequest, MutationOutcome, RepoPath, RepositoryRequest};
    use std::{fs, os::unix::fs::symlink};

    let directory = tempfile::tempdir().unwrap();
    let original = directory.path().join("original");
    let replacement = directory.path().join("replacement");
    for checkout in [&original, &replacement] {
        fs::create_dir(checkout).unwrap();
        git_output(checkout, &["init", "-q"]);
        fs::write(checkout.join("draft.txt"), b"draft\n").unwrap();
    }
    let alias = directory.path().join("checkout");
    symlink("original", &alias).unwrap();
    let path = RepoPath::parse("draft.txt").unwrap();
    let mut request = RepositoryRequest::Discard(DiscardRequest {
        worktree: alias.clone(),
        tracked: Vec::new(),
        untracked: vec![path.clone()],
        confirmed: true,
    });
    let selected = select_repository_worktree(&mut request).unwrap();
    assert_eq!(selected, original.canonicalize().unwrap());
    fs::remove_file(&alias).unwrap();
    symlink("replacement", &alias).unwrap();

    let outcome = run(
        request,
        &RepositoryService::system("git"),
        Some(&fs_safety::Root::open(&selected).unwrap()),
        &CancellationToken::new(),
    )
    .unwrap()
    .into_mutation()
    .unwrap();
    assert_eq!(outcome, MutationOutcome::Applied { paths: vec![path] });
    assert!(!original.join("draft.txt").exists());
    assert_eq!(fs::read(replacement.join("draft.txt")).unwrap(), b"draft\n");
}

#[test]
fn device_stage_keeps_the_checkout_selected_for_the_mutation_lock() {
    use cagents::repository::{PathSelection, RepoPath, RepositoryRequest, StageRequest};
    use std::{fs, os::unix::fs::symlink};

    let directory = tempfile::tempdir().unwrap();
    let original = directory.path().join("original");
    let replacement = directory.path().join("replacement");
    for checkout in [&original, &replacement] {
        fs::create_dir(checkout).unwrap();
        git_output(checkout, &["init", "-q"]);
        fs::write(checkout.join("draft.txt"), b"draft\n").unwrap();
    }
    let alias = directory.path().join("checkout");
    symlink("original", &alias).unwrap();
    let mut request = RepositoryRequest::Stage(StageRequest {
        worktree: alias.clone(),
        selection: vec![PathSelection::new(RepoPath::parse("draft.txt").unwrap())],
    });
    let selected = select_repository_worktree(&mut request).unwrap();
    assert_eq!(selected, original.canonicalize().unwrap());
    fs::remove_file(&alias).unwrap();
    symlink("replacement", &alias).unwrap();

    run(
        request,
        &RepositoryService::system("git"),
        Some(&fs_safety::Root::open(&selected).unwrap()),
        &CancellationToken::new(),
    )
    .unwrap()
    .into_mutation()
    .unwrap();
    assert_eq!(git_output(&original, &["ls-files"]), b"draft.txt\n");
    assert!(git_output(&replacement, &["ls-files"]).is_empty());
}

#[test]
fn source_control_requests_are_answered_by_the_devices_git() {
    use cagents::repository::{
        ChangeArea, CommitOutcome, CommitRequest, DiffBasis, DiffContent, DiffRequest, DiffSide,
        MutationOutcome, PathSelection, RepoPath, RepositoryReply, RepositoryRequest,
        SnapshotOptions, SnapshotRead, StageRequest,
    };
    let directory = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(directory.path()).unwrap();
    for arguments in [
        &["init", "-q", "--template="][..],
        &["config", "user.name", "Test"],
        &["config", "user.email", "test@example.invalid"],
        &["config", "commit.gpgSign", "false"],
        &["config", "core.hooksPath", "/dev/null"],
    ] {
        git_output(&root, arguments);
    }
    std::fs::write(root.join("notes.txt"), "one\n").unwrap();
    git_output(&root, &["add", "notes.txt"]);
    git_output(&root, &["commit", "-qm", "first"]);
    std::fs::write(root.join("notes.txt"), "one\ntwo\n").unwrap();
    // Each request crosses the wire as a window sends it.
    let answer = |request: RepositoryRequest| -> RepositoryReply {
        let operation = Operation::Repository(serde_json::to_string(&request).unwrap());
        let operation: Operation =
            postcard::from_bytes(&postcard::to_allocvec(&operation).unwrap()).unwrap();
        let Operation::Repository(request) = operation else {
            panic!("a serialized repository request must decode as a repository request");
        };
        let reply = execute(request).unwrap();
        let reply: Reply = postcard::from_bytes(&postcard::to_allocvec(&reply).unwrap()).unwrap();
        let Reply::Repository(encoded) = reply else {
            panic!("a repository request has a repository reply");
        };
        serde_json::from_str(&encoded).unwrap()
    };
    let snapshot = |answer: &dyn Fn(RepositoryRequest) -> RepositoryReply| {
        let read = answer(RepositoryRequest::Snapshot {
            worktree: root.clone(),
            options: SnapshotOptions::default(),
            previous: None,
            files: false,
        })
        .into_snapshot()
        .unwrap();
        let SnapshotRead::Changed { snapshot, .. } = read else {
            panic!("a read with no previous digest is a change");
        };
        snapshot
    };
    let before = snapshot(&answer);
    assert!(
        before.files.paths.is_empty(),
        "the listing stays on the device"
    );
    assert_eq!(before.files.tracked_count, 1);
    let [entry] = before.status.entries.as_slice() else {
        panic!("one changed file: {:?}", before.status.entries);
    };
    assert_eq!(entry.area, ChangeArea::Unstaged);
    let path = RepoPath::parse(std::path::Path::new("notes.txt")).unwrap();
    let diff = answer(RepositoryRequest::Diff(DiffRequest {
        worktree: root.clone(),
        basis: DiffBasis::IndexToWorktree,
        path: path.clone(),
        old_path: None,
    }))
    .into_diff()
    .unwrap();
    assert!(matches!(
        diff,
        DiffContent::Comparison { new: DiffSide::Text { ref text, .. }, .. } if text == "one\ntwo\n"
    ));
    let staged = answer(RepositoryRequest::Stage(StageRequest {
        worktree: root.clone(),
        selection: vec![PathSelection::new(path)],
    }))
    .into_mutation()
    .unwrap();
    assert!(
        matches!(staged, MutationOutcome::Applied { .. }),
        "{staged:?}"
    );
    let after = snapshot(&answer);
    assert_eq!(after.status.entries[0].area, ChangeArea::Staged);

    let commit = answer(RepositoryRequest::Commit {
        request: CommitRequest {
            worktree: root.clone(),
            message: "#42 Keep the full subject".into(),
        },
        amend: false,
    });
    let RepositoryReply::Commit(CommitOutcome::Created { oid, warnings }) = commit else {
        panic!("expected a created commit, got {commit:?}");
    };
    assert!(warnings.is_empty());
    assert_eq!(
        git_output(&root, &["rev-parse", "HEAD"]).strip_suffix(b"\n"),
        Some(oid.as_str().as_bytes())
    );
    assert_eq!(
        git_output(&root, &["log", "-1", "--format=%s"]),
        b"#42 Keep the full subject\n"
    );
    assert!(snapshot(&answer).status.entries.is_empty());
}

#[test]
fn an_expired_device_push_does_not_start_another_git_command() {
    use cagents::process::{CancellationToken, CommandSpec, ProcessExecutor, ProcessFailureKind};
    let executor = DevicePushExecutor {
        deadline: std::time::Instant::now(),
    };
    let failure = executor
        .execute(&CommandSpec::new("git"), &CancellationToken::new())
        .unwrap_err();
    assert_eq!(failure.kind, ProcessFailureKind::TimedOut);
    assert!(!failure.started);
}

/// A device reads a project's GitHub through its own checkout's remotes,
/// and says where each checkout's branch pushes, with no gh asked when no
/// remote is on GitHub.
#[test]
fn a_device_reads_github_through_its_checkouts_remotes() {
    use cagents::github::{GitHubAvailability, GitHubRepoKey};
    use cagents::repository::{GitHubRead, RepositoryReply, RepositoryRequest};

    let directory = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(directory.path()).unwrap();
    for arguments in [
        &["init", "-q", "--template=", "-b", "main"][..],
        // Fetched from this disk, pushed to GitHub: the fetch URL names no
        // GitHub repository, so the project isn't associated with one, but
        // its branch pushes to one.
        &["remote", "add", "fork", "file:///nowhere"],
        &[
            "remote",
            "set-url",
            "--push",
            "fork",
            "https://github.com/o/r",
        ],
        &["config", "branch.main.pushRemote", "fork"],
    ] {
        git_output(&root, arguments);
    }
    let request = RepositoryRequest::GitHub {
        worktree: root.clone(),
        revalidate: false,
        branches: vec![(root.clone(), "main".into())],
    };
    let Reply::Repository(encoded) = execute(serde_json::to_string(&request).unwrap()).unwrap()
    else {
        panic!("a repository request has a repository reply");
    };
    let reply: RepositoryReply = serde_json::from_str(&encoded).unwrap();
    assert_eq!(
        reply,
        RepositoryReply::GitHub(GitHubRead {
            availability: GitHubAvailability::NotAssociated,
            head_repositories: vec![(
                root,
                GitHubRepoKey::new("github.com", None, "o", "r").unwrap()
            )],
        })
    );
}

/// A device from before a request was added refuses it in words the window
/// recognizes, so it can say to update the device.
#[test]
fn an_unknown_request_says_the_device_predates_it() {
    let error = execute(r#"{"Later":{"worktree":"/srv"}}"#.into()).unwrap_err();
    assert!(crate::predates_request(&error), "{error}");
    assert!(!crate::predates_request("gh: connection refused"));
}
