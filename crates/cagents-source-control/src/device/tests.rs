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
    let error = repository(
        RepositoryRequest::Snapshot {
            worktree: checkout.clone(),
            options: SnapshotOptions::default(),
            previous: None,
            files: false,
            ignored: false,
        },
        MAX_DEVICE_IMAGE_BYTES,
        None,
    )
    .unwrap_err();
    assert!(error.contains("The device checkout could not be found"));
    assert!(error.contains(checkout.to_string_lossy().as_ref()));
}

#[test]
fn device_mentions_report_missing_checkouts_and_oversized_encoded_listings() {
    let directory = tempfile::tempdir().unwrap();
    let checkout = directory.path().join("checkout");
    let request = RepositoryRequest::MentionFiles {
        worktree: checkout.clone(),
        previous: None,
    };
    let Reply::Repository(missing) =
        execute(serde_json::to_string(&request).unwrap(), None).unwrap()
    else {
        panic!("expected a repository reply");
    };
    let decode = |reply: &str| {
        serde_json::from_str::<RepositoryReply>(reply)
            .unwrap()
            .into_mention_files()
            .unwrap()
    };
    assert_eq!(
        decode(&missing),
        MentionFilesRead::Unavailable(MentionFilesUnavailable::CheckoutMissing)
    );

    std::fs::create_dir(&checkout).unwrap();
    git_output(&checkout, &["init", "-q", "--template="]);
    let filename = format!("{}.txt", "\n".repeat(64));
    std::fs::write(checkout.join(&filename), "").unwrap();
    let encoded = repository(request.clone(), MAX_DEVICE_IMAGE_BYTES, None).unwrap();
    let MentionFilesRead::Listed { paths, digest } = decode(&encoded) else {
        panic!("expected an initial listing");
    };
    assert_eq!(paths, [filename]);
    let oversized = repository(request, encoded.len() - 1, None).unwrap();
    assert_eq!(
        decode(&oversized),
        MentionFilesRead::Unavailable(MentionFilesUnavailable::TooLarge)
    );

    // The inner JSON is a length-prefixed string in the outer postcard
    // frame. Its escaped file names are counted only once.
    let message = cagents::terminal::ipc::ServerMessage::Response {
        response: cagents::terminal::ipc::ServerResponse::DeviceOperation {
            reply: Reply::Repository(encoded.clone()),
        },
    };
    let mut frame = Vec::new();
    cagents::terminal::ipc::write_frame(&mut frame, &message).unwrap();
    assert!(frame.len() < encoded.len() + 4096);
    let unchanged = RepositoryRequest::MentionFiles {
        worktree: checkout,
        previous: Some(digest),
    };
    let unchanged = repository(unchanged, 128, None).unwrap();
    assert_eq!(decode(&unchanged), MentionFilesRead::Unchanged);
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
        let reply = execute(request, None).unwrap();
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
            ignored: false,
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

/// A device window's Files panel draws ignored entries muted beside the
/// rest, as a local one does, so the device's Git names them with the read.
#[test]
fn a_browsing_snapshot_names_the_devices_ignored_entries() {
    use cagents::repository::{RepoPath, RepositoryRequest, SnapshotOptions, SnapshotRead};
    let directory = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(directory.path()).unwrap();
    git_output(&root, &["init", "-q", "--template="]);
    std::fs::write(root.join(".gitignore"), "build/\n*.log\n").unwrap();
    std::fs::write(root.join("run.log"), "").unwrap();
    std::fs::create_dir(root.join("build")).unwrap();
    std::fs::write(root.join("build").join("out"), "").unwrap();
    let browse = |ignored| {
        let request = RepositoryRequest::Snapshot {
            worktree: root.clone(),
            options: SnapshotOptions::default(),
            previous: None,
            files: true,
            ignored,
        };
        // As the window sends it, and as the device answers.
        let request = serde_json::from_str(&serde_json::to_string(&request).unwrap()).unwrap();
        let reply = run(
            request,
            &RepositoryService::system("git"),
            None,
            &CancellationToken::new(),
        )
        .unwrap();
        serde_json::from_str::<cagents::repository::RepositoryReply>(
            &serde_json::to_string(&reply).unwrap(),
        )
        .unwrap()
        .into_browsing_snapshot()
        .unwrap()
    };
    let path = |path: &str| RepoPath::parse(std::path::Path::new(path)).unwrap();
    let (read, ignored) = browse(true);
    assert_eq!(ignored.ignored, [path("run.log")]);
    assert_eq!(ignored.ignored_directories, [path("build")]);
    let SnapshotRead::Changed { snapshot, .. } = read else {
        panic!("a read with no previous digest is a change");
    };
    assert!(snapshot.files.paths.contains(&path(".gitignore")));
    let (_, ignored) = browse(false);
    assert!(ignored.ignored.is_empty() && ignored.ignored_directories.is_empty());
}

#[test]
fn an_expired_device_push_does_not_start_another_git_command() {
    use cagents::process::{CancellationToken, CommandSpec, ProcessExecutor, ProcessFailureKind};
    let executor = DeadlineExecutor {
        deadline: std::time::Instant::now(),
        per_command: std::time::Duration::from_secs(30),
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
    let Reply::Repository(encoded) =
        execute(serde_json::to_string(&request).unwrap(), None).unwrap()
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
    let error = execute(r#"{"Later":{"worktree":"/srv"}}"#.into(), None).unwrap_err();
    assert!(crate::predates_request(&error), "{error}");
    assert!(!crate::predates_request("gh: connection refused"));
}

/// gh's GitHub reads and pull request creation run under a deadline within
/// the window's two-minute wait, each command under one shorter still, so a
/// hung gh can't outlive the window's request and pile up behind the next.
#[test]
fn a_device_github_request_runs_under_a_deadline() {
    use cagents::process::{CancellationToken, CommandSpec, ProcessExecutor, ProcessFailureKind};
    use cagents::repository::RepositoryRequest;
    use std::time::Duration;

    let github = RepositoryRequest::GitHub {
        worktree: "/srv".into(),
        revalidate: true,
        branches: Vec::new(),
    };
    let executor = DeadlineExecutor::for_request(&github).unwrap();
    let budget = executor
        .deadline
        .saturating_duration_since(std::time::Instant::now());
    assert!(budget < Duration::from_secs(120), "{budget:?}");
    assert!(executor.per_command < budget);
    let create = RepositoryRequest::CreatePullRequest {
        worktree: "/srv".into(),
        request: cagents::github::CreatePullRequestRequest {
            repository: cagents::github::GitHubRepoKey::new("github.com", None, "o", "r").unwrap(),
            base: "main".into(),
            head: "feat".into(),
            title: "Feat".into(),
            body: String::new(),
            draft: false,
            labels: Vec::new(),
            reviewers: Vec::new(),
        },
    };
    assert!(DeadlineExecutor::for_request(&create).is_some());

    let executor = DeadlineExecutor {
        deadline: std::time::Instant::now() + Duration::from_secs(60),
        per_command: Duration::from_millis(200),
    };
    let started = std::time::Instant::now();
    let failure = executor
        .execute(
            &CommandSpec::new("sleep").arg("30"),
            &CancellationToken::new(),
        )
        .unwrap_err();
    assert_eq!(failure.kind, ProcessFailureKind::TimedOut);
    assert!(started.elapsed() < Duration::from_secs(10));
}

/// The device's gh runs through the request's executor, and so under its
/// deadline, rather than one of its own.
#[test]
fn a_device_github_read_runs_gh_through_the_requests_executor() {
    use cagents::process::{
        CancellationToken, CommandSpec, ProcessExecutor, ProcessFailure, ProcessFailureKind,
        ProcessOutput, SystemProcessExecutor, process_failure,
    };
    use cagents::repository::{RepositoryReply, RepositoryRequest, RepositoryService};

    #[derive(Default)]
    struct Refusing(std::sync::Mutex<Vec<std::path::PathBuf>>);
    impl ProcessExecutor for Refusing {
        fn execute(
            &self,
            command: &CommandSpec,
            cancellation: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            if command.program.ends_with("gh") {
                self.0.lock().unwrap().push(command.program.clone());
                return Err(process_failure(
                    command,
                    ProcessFailureKind::TimedOut,
                    "refused",
                    false,
                ));
            }
            SystemProcessExecutor.execute(command, cancellation)
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(directory.path()).unwrap();
    git_output(&root, &["init", "-q", "--template=", "-b", "main"]);
    git_output(
        &root,
        &["remote", "add", "origin", "https://github.com/o/r"],
    );
    let executor = std::sync::Arc::new(Refusing::default());
    let service = RepositoryService::new("git", executor.clone());
    let reply = crate::run(
        RepositoryRequest::GitHub {
            worktree: root,
            revalidate: false,
            branches: Vec::new(),
        },
        &service,
        None,
        &CancellationToken::new(),
    )
    .unwrap();
    let RepositoryReply::GitHub(read) = reply else {
        panic!("a GitHub read has a GitHub reply");
    };
    assert!(!executor.0.lock().unwrap().is_empty(), "{read:?}");
}
