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
        BootInstant::now(),
        None,
    )
    .unwrap_err();
    assert!(error.contains("The device checkout could not be found"));
    assert!(error.contains(checkout.to_string_lossy().as_ref()));
}

#[test]
fn a_missing_device_checkout_refuses_a_review_change_before_launch() {
    use cagents::github_identity::GitHubRepoKey;
    use cagents::repository::ReviewOperation;

    let directory = tempfile::tempdir().unwrap();
    let checkout = directory.path().join("removed-worktree");
    let request = RepositoryRequest::Review {
        worktree: checkout.clone(),
        operation: ReviewOperation::DeleteComment {
            repository: GitHubRepoKey::new("github.com", None, "octo-org", "demo").unwrap(),
            comment_id: "PRRC_1".into(),
        },
    };
    let Reply::Repository(encoded) = execute(serde_json::to_string(&request).unwrap()).unwrap()
    else {
        panic!("expected a repository reply");
    };
    let reply = serde_json::from_str::<RepositoryReply>(&encoded).unwrap();
    let Err(ReviewFailure::Refused(message)) = reply.into_review().unwrap() else {
        panic!("the checkout rejection must be a review refusal");
    };
    assert!(message.contains("The device checkout could not be found"));
    assert!(message.contains(checkout.to_str().unwrap()));
}

#[test]
fn device_mentions_report_missing_checkouts_and_oversized_encoded_listings() {
    let directory = tempfile::tempdir().unwrap();
    let checkout = directory.path().join("checkout");
    let request = RepositoryRequest::MentionFiles {
        worktree: checkout.clone(),
        previous: None,
    };
    let Reply::Repository(missing) = execute(serde_json::to_string(&request).unwrap()).unwrap()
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
    let encoded = repository(
        request.clone(),
        MAX_DEVICE_IMAGE_BYTES,
        None,
        BootInstant::now(),
        None,
    )
    .unwrap();
    let MentionFilesRead::Listed { paths, digest } = decode(&encoded) else {
        panic!("expected an initial listing");
    };
    assert_eq!(paths, [filename]);
    let oversized = repository(request, encoded.len() - 1, None, BootInstant::now(), None).unwrap();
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
    let unchanged = repository(unchanged, 128, None, BootInstant::now(), None).unwrap();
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

/// The undo goes to the checkout a window discarded in, as one request after
/// another through the device's own answers.
#[test]
fn a_device_undoes_a_discard_in_the_checkout_it_was_asked_about() {
    use cagents::repository::{DiscardRequest, PathSelection, RepoPath, RepositoryRequest};
    use std::fs;

    let directory = tempfile::tempdir().unwrap();
    let checkout = directory.path().join("checkout");
    fs::create_dir(&checkout).unwrap();
    git_output(&checkout, &["init", "-q"]);
    fs::write(checkout.join("notes"), b"committed\n").unwrap();
    git_output(&checkout, &["add", "notes"]);
    fs::write(checkout.join("notes"), b"work\n").unwrap();
    let path = RepoPath::parse("notes").unwrap();
    let ask = |request| {
        let reply = repository(request, usize::MAX, None, BootInstant::now(), None).unwrap();
        serde_json::from_str::<RepositoryReply>(&reply).unwrap()
    };
    let list = || {
        ask(RepositoryRequest::SavedDiscards {
            worktree: checkout.clone(),
        })
        .into_saved_discards()
        .unwrap()
    };

    let discarded = ask(RepositoryRequest::DiscardUndoably(DiscardRequest {
        worktree: checkout.clone(),
        tracked: vec![PathSelection::new(path.clone())],
        untracked: Vec::new(),
        confirmed: true,
    }))
    .into_discarded()
    .unwrap();
    assert_eq!(fs::read(checkout.join("notes")).unwrap(), b"committed\n");
    let saved = discarded.saved().unwrap();
    assert_eq!(saved.paths, [path]);
    assert_eq!(list(), std::slice::from_ref(&saved));

    let undone = ask(RepositoryRequest::RestoreDiscarded {
        worktree: checkout.clone(),
        recovery: saved.recovery,
    })
    .into_discarded()
    .unwrap();
    assert_eq!(undone.recovery, None, "{undone:?}");
    assert_eq!(fs::read(checkout.join("notes")).unwrap(), b"work\n");
    assert!(list().is_empty());

    // Each names all its paths, so one answer lists only the latest.
    for number in 0..=crate::OFFERED_DISCARDS {
        let name = format!("draft-{number}");
        fs::write(checkout.join(&name), &name).unwrap();
        ask(RepositoryRequest::DiscardUndoably(DiscardRequest {
            worktree: checkout.clone(),
            tracked: Vec::new(),
            untracked: vec![RepoPath::parse(&name).unwrap()],
            confirmed: true,
        }));
    }
    assert_eq!(list().len(), crate::OFFERED_DISCARDS);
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
        amends: None,
        shown: None,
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

/// What a 0.2.19 window sends names neither the checkout nor the step it
/// showed. This device still commits and continues for it.
#[test]
fn a_commit_and_a_continue_from_an_older_window_are_carried_out() {
    use cagents::repository::{CommitOutcome, MutationOutcome, RepositoryReply};
    let directory = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(directory.path()).unwrap();
    git_output(&root, &["init", "-q", "--template=", "-b", "main"]);
    git_output(&root, &["config", "user.name", "Test"]);
    git_output(&root, &["config", "user.email", "test@example.invalid"]);
    git_output(&root, &["config", "commit.gpgSign", "false"]);
    let answer = |request: serde_json::Value| -> RepositoryReply {
        let Reply::Repository(reply) = execute(request.to_string()).unwrap() else {
            panic!("a repository request has a repository reply");
        };
        serde_json::from_str(&reply).unwrap()
    };
    let edit = |contents: &str| {
        std::fs::write(root.join("file"), contents).unwrap();
        git_output(&root, &["add", "file"]);
    };
    edit("base\n");
    let committed = answer(serde_json::json!({
        "Commit": {
            "request": { "worktree": root, "message": "base" },
            "amend": false,
        }
    }));
    assert!(
        matches!(
            committed,
            RepositoryReply::Commit(CommitOutcome::Created { .. })
        ),
        "{committed:?}"
    );

    git_output(&root, &["checkout", "-q", "-b", "side"]);
    edit("side\n");
    git_output(&root, &["commit", "-qm", "side"]);
    git_output(&root, &["checkout", "-q", "main"]);
    edit("main\n");
    git_output(&root, &["commit", "-qm", "main"]);
    git_output(&root, &["checkout", "-q", "side"]);
    let rebase = std::process::Command::new("git")
        .current_dir(&root)
        .args(["rebase", "-q", "main"])
        .output()
        .unwrap();
    assert!(!rebase.status.success(), "it stops at a conflict");
    edit("both\n");
    let continued = answer(serde_json::json!({
        "Continue": { "worktree": root, "kind": "rebase", "message": "side, resolved" }
    }));
    assert!(
        matches!(
            continued,
            RepositoryReply::Mutation(MutationOutcome::Applied { .. })
        ),
        "{continued:?}"
    );
    assert_eq!(
        git_output(&root, &["log", "--format=%s"]),
        b"side, resolved\nmain\nbase\n"
    );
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

/// One that waited for the worktree too long would be cut off half way.
#[test]
fn a_device_change_starts_only_with_most_of_its_time_left() {
    let fetch = RepositoryRequest::Fetch {
        worktree: "/srv/demo".into(),
        remote: "origin".into(),
    };
    let mut limits = DeadlineExecutor::for_request(&fetch, BootInstant::now()).unwrap();
    assert!(!limits.waited_too_long());
    limits.latest_start = BootInstant::now() - std::time::Duration::from_millis(1);
    assert!(limits.waited_too_long());
}

/// The window's wait began when it asked, not once a daemon that was closing
/// let the change in.
#[test]
fn a_device_changes_time_runs_from_when_it_was_asked_for() {
    let directory = tempfile::tempdir().unwrap();
    git_output(directory.path(), &["init", "-q", "--template="]);
    let fetch = RepositoryRequest::Fetch {
        worktree: directory.path().canonicalize().unwrap(),
        remote: "origin".into(),
    };
    let asked = BootInstant::now() - std::time::Duration::from_secs(60);
    let limits = DeadlineExecutor::for_request(&fetch, asked).unwrap();
    assert!(limits.deadline <= asked + cagents::control::DEVICE_OPERATION_DEADLINE);

    let request = serde_json::to_string(&fetch).unwrap();
    let refused = change(&request, asked, &CancellationToken::new()).unwrap_err();
    assert_eq!(refused, STARTED_TOO_LATE);
}

#[test]
fn an_expired_device_push_does_not_start_another_git_command() {
    use cagents::process::{CancellationToken, CommandSpec, ProcessExecutor, ProcessFailureKind};
    let executor = DeadlineExecutor {
        deadline: BootInstant::now(),
        latest_start: BootInstant::now(),
        per_command: std::time::Duration::from_secs(30),
        review: false,
    };
    let failure = executor
        .execute(&CommandSpec::new("git"), &CancellationToken::new())
        .unwrap_err();
    assert_eq!(failure.kind, ProcessFailureKind::TimedOut);
    assert!(!failure.started);
}

/// The fetch before it may have used up the time, as when it waited for
/// another worktree's.
#[test]
fn a_device_pull_joins_nothing_it_would_have_no_time_to_undo() {
    use cagents::process::{CancellationToken, CommandSpec, ProcessExecutor, ProcessFailureKind};
    let executor = DeadlineExecutor {
        deadline: BootInstant::now() + UNDO_JOIN,
        latest_start: BootInstant::now(),
        per_command: std::time::Duration::from_secs(60),
        review: false,
    };
    let run = |arguments: &[&str]| {
        let mut command = CommandSpec::new("true");
        command.arguments = arguments.iter().map(Into::into).collect();
        executor.execute(&command, &CancellationToken::new())
    };
    for how in [PullHow::FastForward, PullHow::Merge, PullHow::Rebase] {
        let failure = run(crate::upstream::join_arguments(how)).unwrap_err();
        assert_eq!(failure.kind, ProcessFailureKind::TimedOut);
        assert!(!failure.started);
    }
    run(&["merge", "--abort"]).unwrap();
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
    let executor = DeadlineExecutor::for_request(&github, BootInstant::now()).unwrap();
    let budget = executor.deadline.remaining();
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
    assert!(DeadlineExecutor::for_request(&create, BootInstant::now()).is_some());
    // A commit's hooks end soon enough for the window to hear what they said.
    let commit = RepositoryRequest::Commit {
        request: cagents::repository::CommitRequest {
            worktree: "/srv".into(),
            message: "subject".into(),
        },
        amend: false,
        amends: None,
        shown: None,
    };
    let commit = DeadlineExecutor::for_request(&commit, BootInstant::now()).unwrap();
    let budget = commit.deadline.remaining();
    assert!(budget < cagents::control::DEVICE_OPERATION_DEADLINE);
    assert!(commit.per_command < budget);

    let executor = DeadlineExecutor {
        deadline: BootInstant::now() + Duration::from_secs(60),
        latest_start: BootInstant::now(),
        per_command: Duration::from_millis(200),
        review: false,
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

/// A repository's listing is a page of its latest pull requests. The device
/// asks GitHub about the checked-out branches that page leaves out, and takes
/// one that ended only for the commit it ended at.
#[test]
fn a_device_finds_the_pull_requests_its_listing_left_out() {
    use cagents::github::{GitHubRepoKey, GitHubService, PullRequest};
    use cagents::process::{
        CancellationToken, CommandSpec, ProcessExecutor, ProcessFailure, ProcessOutput,
    };
    use cagents::repository::RepositoryService;
    use std::sync::{Arc, Mutex};

    /// Answers each branch asked about from `pull_requests`.
    struct Forge {
        pull_requests: Vec<serde_json::Value>,
        asked: Mutex<Vec<String>>,
        fail: bool,
    }
    impl ProcessExecutor for Forge {
        fn execute(
            &self,
            command: &CommandSpec,
            _: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            let mut repository = serde_json::Map::new();
            for argument in &command.arguments {
                let argument = argument.to_string_lossy();
                if let Some((name, branch)) = argument.split_once('=')
                    && let Some(index) = name.strip_prefix('b')
                    && index.parse::<usize>().is_ok()
                {
                    self.asked.lock().unwrap().push(branch.to_owned());
                    let nodes = self
                        .pull_requests
                        .iter()
                        .filter(|pull_request| pull_request["headRefName"] == branch)
                        .collect::<Vec<_>>();
                    repository.insert(name.to_owned(), serde_json::json!({ "nodes": nodes }));
                }
            }
            Ok(ProcessOutput {
                success: !self.fail,
                exit_code: Some(i32::from(self.fail)),
                signal: None,
                stdout: serde_json::json!({"data": {"repository": repository}})
                    .to_string()
                    .into_bytes(),
                stderr: if self.fail {
                    b"HTTP 502".to_vec()
                } else {
                    Vec::new()
                },
            })
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(directory.path()).unwrap();
    git_output(&root, &["init", "-q", "--template=", "-b", "main"]);
    git_output(
        &root,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "Start",
        ],
    );
    for branch in ["open", "merged", "moved-on"] {
        git_output(&root, &["branch", branch]);
    }
    let tip = String::from_utf8(git_output(&root, &["rev-parse", "HEAD"])).unwrap();
    let tip = tip.trim();
    let elsewhere = "a".repeat(40);
    let pull_request = |number: u64, branch: &str, head: &str, state: &str| {
        serde_json::json!({
            "number": number, "title": format!("Change {number}"), "state": state,
            "isDraft": false, "headRefName": branch, "headRefOid": head,
            "baseRefName": "main", "updatedAt": "2026-01-01T00:00:00Z",
            "url": format!("https://github.example.invalid/o/r/pull/{number}"),
            "headRepository": {"name": "r", "owner": {"login": "o"}},
            "headRef": null,
        })
    };
    // A host of its own: a failure rests its host for the whole process.
    let repository = GitHubRepoKey::new("github.example.invalid", None, "o", "r").unwrap();
    let service = RepositoryService::system("git");
    let read = |forge: &Arc<Forge>, listed: &[PullRequest], branches: &[&str]| {
        crate::unlisted_pull_requests(
            &service,
            &GitHubService::new("gh", forge.clone()),
            &root,
            &repository,
            listed.iter(),
            branches.iter().map(|branch| (*branch, &repository)),
            &CancellationToken::new(),
        )
    };
    let forge = |fail| {
        Arc::new(Forge {
            pull_requests: vec![
                pull_request(1, "open", &elsewhere, "OPEN"),
                pull_request(2, "merged", tip, "MERGED"),
                pull_request(3, "moved-on", &elsewhere, "MERGED"),
            ],
            asked: Mutex::default(),
            fail,
        })
    };
    let numbers =
        |found: &[PullRequest]| found.iter().map(|found| found.number).collect::<Vec<_>>();

    let answering = forge(false);
    // Two checkouts of one branch ask once, and one Git doesn't have, never.
    let branches = ["open", "merged", "moved-on", "open", "unborn"];
    let found = read(&answering, &[], &branches);
    assert_eq!(numbers(&found), [1, 2]);
    assert_eq!(
        *answering.asked.lock().unwrap(),
        ["open", "merged", "moved-on"]
    );

    // What the listing shows isn't asked about again.
    let quiet = forge(false);
    assert!(read(&quiet, &found, &["open", "merged"]).is_empty());
    assert!(read(&quiet, &found, &[]).is_empty());
    assert!(quiet.asked.lock().unwrap().is_empty());

    // A pull request GitHub no longer has for a branch is forgotten.
    let gone = Arc::new(Forge {
        pull_requests: Vec::new(),
        asked: Mutex::default(),
        fail: false,
    });
    assert!(read(&gone, &[], &["merged"]).is_empty());

    // While GitHub doesn't answer, a branch keeps what was last found for it.
    let failing = forge(true);
    let kept = read(&failing, &[], &["open", "merged", "moved-on", "main"]);
    assert_eq!(numbers(&kept), [1]);
    assert!(!failing.asked.lock().unwrap().is_empty());
}

/// A device window's review is answered by the daemon's own Git in the
/// checkout it resolves: the pull request's range is fetched into the
/// checkout's private refs, compared and pruned there, and what the window
/// sends that no review would is refused before anything runs.
#[test]
fn a_device_answers_a_pull_request_reviews_git() {
    use cagents::repository::{
        Oid, PullRequestFetch, RepositoryReply, RepositoryRequest, ReviewAnswer, ReviewFailure,
        ReviewOperation, ValidatedBranchName,
    };
    use std::{fs, os::unix::fs::symlink};

    let directory = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(directory.path()).unwrap();
    let upstream = root.join("upstream");
    fs::create_dir(&upstream).unwrap();
    let commit = |message: &str| {
        git_output(
            &upstream,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-qam",
                message,
            ],
        )
    };
    git_output(&upstream, &["init", "-q", "--template=", "-b", "main"]);
    fs::write(upstream.join("lib.rs"), "fn main() {}\n").unwrap();
    git_output(&upstream, &["add", "lib.rs"]);
    commit("Start");
    git_output(&upstream, &["checkout", "-qb", "feature"]);
    fs::write(upstream.join("lib.rs"), "fn main() { run(); }\n").unwrap();
    commit("Run");
    git_output(&upstream, &["update-ref", "refs/pull/7/head", "feature"]);
    git_output(&upstream, &["checkout", "-q", "main"]);
    let commit_at = |revision: &str| {
        Oid::parse(
            String::from_utf8(git_output(&upstream, &["rev-parse", revision]))
                .unwrap()
                .trim(),
        )
        .unwrap()
    };
    let head = commit_at("feature");
    // GitHub recorded this base before the branch moved on.
    let base = commit_at("main");
    fs::write(upstream.join("lib.rs"), "fn main() { start(); }\n").unwrap();
    commit("Move on");
    let checkout = root.join("checkout");
    git_output(
        &root,
        &[
            "clone",
            "-q",
            "--template=",
            upstream.to_str().unwrap(),
            "checkout",
        ],
    );
    // The window names the checkout through a link the daemon resolves.
    let alias = root.join("alias");
    symlink(&checkout, &alias).unwrap();
    let ask = |operation: ReviewOperation| {
        let request = RepositoryRequest::Review {
            worktree: alias.clone(),
            operation,
        };
        let Reply::Repository(encoded) = execute(serde_json::to_string(&request).unwrap()).unwrap()
        else {
            panic!("a repository request has a repository reply");
        };
        serde_json::from_str::<RepositoryReply>(&encoded)
            .unwrap()
            .into_review()
            .unwrap()
    };

    let Ok(ReviewAnswer::Remotes(remotes)) = ask(ReviewOperation::Remotes) else {
        panic!("the checkout's remotes are read");
    };
    assert_eq!(remotes[0].name, "origin");
    let fetch = PullRequestFetch {
        remote: "origin".into(),
        number: 7,
        base_branch: ValidatedBranchName::parse("main").unwrap(),
        base: Some(base.clone()),
        head,
    };
    let Ok(ReviewAnswer::Range(range)) = ask(ReviewOperation::FetchRange(fetch.clone())) else {
        panic!("the range is fetched");
    };
    assert_eq!(range.head, fetch.head);
    assert_eq!(range.base_tip, base);
    let Ok(ReviewAnswer::Entries(entries)) = ask(ReviewOperation::RangeEntries {
        old: range.merge_base.clone(),
        new: range.head.clone(),
    }) else {
        panic!("the range's files are read");
    };
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].added_lines, Some(1));
    assert_eq!(
        git_output(
            &checkout,
            &["for-each-ref", "--format=%(refname)", "refs/cagents/pull/"]
        ),
        b"refs/cagents/pull/7/base\nrefs/cagents/pull/7/head\n"
    );
    let pruned = ask(ReviewOperation::PruneRefs { retain: vec![] });
    assert!(
        matches!(pruned, Ok(ReviewAnswer::Pruned(ref numbers)) if numbers == &[7]),
        "{pruned:?}"
    );
    assert!(git_output(&checkout, &["for-each-ref", "refs/cagents/"]).is_empty());

    // A fetch from anything but one of the checkout's remotes, or of a
    // repository its remotes don't name, is refused without running, even
    // when a repository of that name sits in the checkout, where Git would
    // take a bare name as a path.
    git_output(
        &checkout,
        &[
            "clone",
            "-q",
            "--template=",
            upstream.to_str().unwrap(),
            "upstream",
        ],
    );
    git_output(
        &checkout.join("upstream"),
        &["update-ref", "refs/pull/7/head", "origin/feature"],
    );
    for remote in ["--upload-pack=touch owned", "../upstream", "upstream"] {
        let refused = ask(ReviewOperation::FetchRange(PullRequestFetch {
            remote: remote.into(),
            ..fetch.clone()
        }));
        assert!(
            matches!(&refused, Err(ReviewFailure::Refused(_))),
            "{remote}: {refused:?}"
        );
    }
    let elsewhere = ask(ReviewOperation::Context(
        cagents::github_identity::PullRequestKey::new(
            cagents::github::GitHubRepoKey::new("github.com", None, "octo-org", "demo").unwrap(),
            7,
        )
        .unwrap(),
    ));
    assert!(
        matches!(&elsewhere, Err(ReviewFailure::Refused(message)) if message.contains("none of the remotes of")),
        "{elsewhere:?}"
    );
    assert!(!root.join("checkout/owned").exists());
}

/// A review's Git runs confined to the checkout the daemon chose, and
/// neither it nor gh is pointed elsewhere by the daemon's environment.
#[test]
fn a_reviews_commands_are_confined() {
    use cagents::process::CommandSpec;
    use std::ffi::OsString;

    let git = confined(&CommandSpec::new("git").args(["-C", "/srv/demo", "merge-base", "a", "b"]));
    assert_eq!(
        git.arguments,
        [
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "safe.bareRepository=explicit",
            "-C",
            "/srv/demo",
            "merge-base",
            "a",
            "b"
        ]
        .map(OsString::from)
    );
    let set = |command: &CommandSpec, name: &str, value: &str| {
        command
            .environment
            .iter()
            .any(|(set, to)| set == name && to == value)
    };
    for (name, value) in [("GIT_PAGER", "cat"), ("GIT_TERMINAL_PROMPT", "0")] {
        assert!(set(&git, name, value), "{name}");
    }
    // The system's configuration is the administrator's: its credential
    // helpers, proxies and certificates still apply.
    assert!(
        !git.environment
            .iter()
            .any(|(name, _)| name == "GIT_CONFIG_NOSYSTEM")
    );
    let gh = confined(&CommandSpec::new("gh").args(["api", "graphql"]));
    for (name, value) in [("GH_PAGER", "cat"), ("GH_PROMPT_DISABLED", "1")] {
        assert!(set(&gh, name, value), "{name}");
    }
    assert_eq!(gh.arguments, ["api", "graphql"].map(OsString::from));
    for name in ["GIT_DIR", "GIT_CONFIG_PARAMETERS", "GH_HOST", "GH_REPO"] {
        assert!(
            git.removed_environment
                .iter()
                .any(|removed| removed == name)
                && gh.removed_environment.iter().any(|removed| removed == name),
            "{name}"
        );
    }
    let review = RepositoryRequest::Review {
        worktree: "/srv".into(),
        operation: cagents::repository::ReviewOperation::Remotes,
    };
    assert!(
        DeadlineExecutor::for_request(&review, BootInstant::now())
            .unwrap()
            .review
    );
}

#[test]
fn a_delayed_repository_save_cannot_replace_the_bytes_acknowledged_by_either_editor() {
    use cagents::device_service::editor::{Reply as EditorReply, Request as EditorRequest};
    use cagents::repository::editor_file::{
        FileReadReply, FileReadRequest, FileWriteOutcome, FileWriteRequest, SaveExpectation,
    };

    fn ask(request: RepositoryRequest) -> RepositoryReply {
        let Reply::Repository(encoded) = execute(serde_json::to_string(&request).unwrap()).unwrap()
        else {
            panic!("expected a repository reply");
        };
        serde_json::from_str(&encoded).unwrap()
    }

    for write_from_device_files in [false, true] {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let root = directory.path().canonicalize().unwrap();
        let path = PathBuf::from("notes.txt");
        std::fs::write(root.join(&path), "original").unwrap();

        let RepositoryReply::File(FileReadReply::Part {
            revision: Some(base),
            bytes,
            ..
        }) = ask(RepositoryRequest::ReadFile(FileReadRequest {
            worktree: root.clone(),
            path: path.clone(),
            offset: 0,
            expected: None,
        }))
        else {
            panic!("expected the repository editor's exact read");
        };
        let request = |content: &str| {
            RepositoryRequest::WriteFile(FileWriteRequest {
                worktree: root.clone(),
                path: path.clone(),
                expected: SaveExpectation::Observed {
                    revision: base,
                    content_hash: Some(*blake3::hash(&bytes).as_bytes()),
                },
                content: content.into(),
            })
        };
        let delayed = request("late edit");
        let committed = std::thread::scope(|scope| {
            let (release, held) = std::sync::mpsc::channel();
            let older = scope.spawn(move || {
                held.recv().unwrap();
                ask(delayed)
            });
            let committed = if write_from_device_files {
                let EditorReply::Saved(saved) =
                    cagents::device_service::editor::execute(EditorRequest::Write {
                        root: root.clone(),
                        path: path.clone(),
                        expected: "original".into(),
                        revision: base,
                        content: "original".into(),
                    })
                    .unwrap()
                else {
                    panic!("expected the Device Files save acknowledgment");
                };
                saved.revision.unwrap()
            } else {
                let RepositoryReply::FileWritten(FileWriteOutcome::SavedObserved {
                    revision: Some(revision),
                    ..
                }) = ask(request("original"))
                else {
                    panic!("expected the repository editor's save acknowledgment");
                };
                revision
            };
            release.send(()).unwrap();
            assert!(matches!(
                older.join().unwrap(),
                RepositoryReply::FileWritten(FileWriteOutcome::Conflict { .. })
            ));
            committed
        });
        assert_ne!(committed, base);
        let older_viewer = cagents::device_service::editor::execute(EditorRequest::Write {
            root: root.clone(),
            path: path.clone(),
            expected: "original".into(),
            revision: base,
            content: "late Device Files edit".into(),
        })
        .unwrap_err();
        assert!(older_viewer.contains("file changed on the device"));
        for expected in [
            SaveExpectation::Any,
            SaveExpectation::OneOf(vec![*blake3::hash(&bytes).as_bytes()]),
        ] {
            let legacy = RepositoryRequest::WriteFile(FileWriteRequest {
                worktree: root.clone(),
                path: path.clone(),
                expected,
                content: "a save from before revision checks".into(),
            });
            let error = execute(serde_json::to_string(&legacy).unwrap()).unwrap_err();
            assert!(error.contains("Update the window"));
        }
        assert_eq!(
            std::fs::read_to_string(root.join(&path)).unwrap(),
            "original"
        );

        // Either editor's acknowledged revision is the one the next read
        // names, so the next ordinary save from it is accepted.
        let RepositoryReply::File(FileReadReply::Part {
            revision: Some(reread),
            ..
        }) = ask(RepositoryRequest::ReadFile(FileReadRequest {
            worktree: root.clone(),
            path: path.clone(),
            offset: 0,
            expected: None,
        }))
        else {
            panic!("expected the repository editor's exact read");
        };
        assert_eq!(reread, committed);
        let RepositoryReply::FileWritten(FileWriteOutcome::SavedObserved {
            revision: Some(next),
            ..
        }) = ask(RepositoryRequest::WriteFile(FileWriteRequest {
            worktree: root.clone(),
            path: path.clone(),
            expected: SaveExpectation::Observed {
                revision: committed,
                content_hash: Some(*blake3::hash(b"original").as_bytes()),
            },
            content: "next".into(),
        }))
        else {
            panic!("expected the next save over the acknowledged revision");
        };
        assert_ne!(next, committed);
        assert_eq!(std::fs::read_to_string(root.join(&path)).unwrap(), "next");
    }
}

/// A commit's hooks and a push hold the worktree for a while. A save only
/// waits for another save of its file.
#[test]
fn a_save_does_not_wait_for_a_commit_in_its_worktree() {
    use cagents::repository::editor_file::{
        FileReadReply, FileReadRequest, FileWriteOutcome, FileWriteRequest, SaveExpectation,
    };

    let directory = tempfile::tempdir_in("/var/tmp").unwrap();
    let root = directory.path().canonicalize().unwrap();
    std::fs::write(root.join("notes.txt"), "original").unwrap();
    let ask = |request: RepositoryRequest| -> RepositoryReply {
        let Reply::Repository(encoded) = execute_request_for_peer(request, None).unwrap() else {
            panic!("expected a repository reply");
        };
        serde_json::from_str(&encoded).unwrap()
    };
    let RepositoryReply::File(FileReadReply::Part {
        revision: Some(revision),
        bytes,
        ..
    }) = ask(RepositoryRequest::ReadFile(FileReadRequest {
        worktree: root.clone(),
        path: "notes.txt".into(),
        offset: 0,
        expected: None,
    }))
    else {
        panic!("expected the file");
    };
    let lock = mutation_lock(root.clone());
    let commit = lock.lock().unwrap();
    let (saved, save) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let reply = ask(RepositoryRequest::WriteFile(FileWriteRequest {
                worktree: root.clone(),
                path: "notes.txt".into(),
                expected: SaveExpectation::Observed {
                    revision,
                    content_hash: Some(*blake3::hash(&bytes).as_bytes()),
                },
                content: "edited".into(),
            }));
            saved.send(reply).unwrap();
        });
        let reply = save.recv_timeout(std::time::Duration::from_secs(30));
        // Lets a save that did wait finish, so the test fails rather than hangs.
        drop(commit);
        assert!(matches!(
            reply,
            Ok(RepositoryReply::FileWritten(
                FileWriteOutcome::SavedObserved { .. }
            ))
        ));
    });
    assert_eq!(
        std::fs::read_to_string(root.join("notes.txt")).unwrap(),
        "edited"
    );
}

#[test]
fn a_device_reads_what_each_checkout_holds_and_leaves_out_one_it_cannot() {
    let directory = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(directory.path()).unwrap();
    let (changed, clean) = (root.join("changed"), root.join("clean"));
    for checkout in [&changed, &clean] {
        std::fs::create_dir(checkout).unwrap();
        git_output(checkout, &["init", "-q", "--template=", "-b", "main"]);
        std::fs::write(checkout.join("file"), "text").unwrap();
    }
    git_output(&changed, &["add", "file"]);
    let Reply::Repository(encoded) = execute_request_for_peer(
        RepositoryRequest::Statuses {
            worktree: changed.clone(),
            checkouts: vec![changed.clone(), root.join("removed"), clean.clone()],
        },
        None,
    )
    .unwrap() else {
        panic!("expected a repository reply");
    };
    let mut statuses = serde_json::from_str::<RepositoryReply>(&encoded)
        .unwrap()
        .into_statuses()
        .unwrap();
    statuses.sort_by(|(left, _), (right, _)| left.cmp(right));
    let held = statuses
        .iter()
        .map(|(path, status)| (path, status.dirty.staged, status.untracked_omitted))
        .collect::<Vec<_>>();
    assert_eq!(held, [(&changed, 1, true), (&clean, 0, true)]);
    assert!(statuses.iter().all(|(_, status)| status.entries.is_empty()));
}

/// A repository with a commit, a staged change, a bare remote with nothing in
/// it, and `hook`, which writes down its process and its child's, then waits.
#[cfg(target_os = "linux")]
fn checkout_behind_hook(hook: &str) -> (tempfile::TempDir, PathBuf) {
    use std::os::unix::fs::PermissionsExt;

    let directory = tempfile::tempdir_in("/var/tmp").unwrap();
    let root = directory.path().canonicalize().unwrap().join("checkout");
    std::fs::create_dir(&root).unwrap();
    git_output(&root, &["init", "-q", "--template=", "-b", "main"]);
    git_output(&root, &["init", "-q", "--bare", "../remote.git"]);
    for (name, value) in [
        ("user.name", "Test"),
        ("user.email", "test@example.invalid"),
        ("commit.gpgsign", "false"),
        ("remote.origin.url", "../remote.git"),
        ("remote.origin.fetch", "+refs/heads/*:refs/remotes/origin/*"),
    ] {
        git_output(&root, &["config", name, value]);
    }
    std::fs::write(root.join("file"), "one\n").unwrap();
    git_output(&root, &["add", "file"]);
    git_output(&root, &["commit", "-q", "-m", "first"]);
    std::fs::write(root.join("file"), "two\n").unwrap();
    git_output(&root, &["add", "file"]);
    std::fs::create_dir_all(root.join(".git/hooks")).unwrap();
    let path = root.join(".git/hooks").join(hook);
    std::fs::write(
        &path,
        "#!/bin/sh\nsleep 600 &\necho \"$$ $!\" > .git/pids.new\nmv .git/pids.new .git/pids\nwait\n",
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    (directory, root)
}

#[cfg(target_os = "linux")]
fn commit_in(root: &std::path::Path) -> RepositoryRequest {
    RepositoryRequest::Commit {
        request: cagents::repository::CommitRequest {
            worktree: root.to_owned(),
            message: "second".into(),
        },
        amend: false,
        amends: None,
        shown: None,
    }
}

/// Whether `condition` holds within the time a loaded machine may need.
#[cfg(target_os = "linux")]
fn eventually(condition: impl Fn() -> bool) -> bool {
    let started = std::time::Instant::now();
    while !condition() {
        if started.elapsed() > std::time::Duration::from_secs(60) {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    true
}

/// Cancels `request` once its hook runs, and returns the reply after the hook
/// and the hook's own child have ended.
#[cfg(target_os = "linux")]
fn cancelled_in_its_hook(root: &std::path::Path, request: &RepositoryRequest) -> RepositoryReply {
    let request = serde_json::to_string(request).unwrap();
    let cancellation = CancellationToken::new();
    let reply = std::thread::scope(|scope| {
        let changing = scope.spawn(|| change(&request, BootInstant::now(), &cancellation));
        let running = eventually(|| root.join(".git/pids").exists() || changing.is_finished());
        cancellation.cancel();
        let reply = changing.join().unwrap().unwrap();
        assert!(running, "the hook never ran");
        reply
    });
    let pids = std::fs::read_to_string(root.join(".git/pids"))
        .unwrap_or_else(|_| panic!("the hook never ran: {reply}"));
    for pid in pids.split_whitespace() {
        // Whoever adopted it may not have reaped it yet.
        assert!(
            eventually(|| {
                std::fs::read_to_string(format!("/proc/{pid}/stat"))
                    .map_or(true, |stat| stat.contains(") Z "))
            }),
            "a process of the hook outlived the change"
        );
    }
    serde_json::from_str(&reply).unwrap()
}

#[cfg(target_os = "linux")]
#[test]
fn cancelling_a_commit_ends_its_hook_and_leaves_the_checkout_as_it_was() {
    use cagents::repository::CommitOutcome;

    let (_directory, root) = checkout_behind_hook("pre-commit");
    let before = git_output(&root, &["rev-parse", "HEAD"]);
    let reply = cancelled_in_its_hook(&root, &commit_in(&root));
    assert!(
        matches!(
            reply,
            RepositoryReply::Commit(CommitOutcome::NotCreated { .. })
        ),
        "{reply:?}"
    );
    assert_eq!(git_output(&root, &["rev-parse", "HEAD"]), before);
    assert_eq!(
        git_output(&root, &["diff", "--cached", "--name-only"]),
        b"file\n"
    );
    assert!(!root.join(".git/index.lock").exists());
}

#[cfg(target_os = "linux")]
#[test]
fn cancelling_a_push_ends_its_hook_and_publishes_nothing() {
    use cagents::repository::{PushOutcome, PushRequest, PushTarget, ValidatedBranchName};

    let (_directory, root) = checkout_behind_hook("pre-push");
    let branch = ValidatedBranchName::parse("main").unwrap();
    let reply = cancelled_in_its_hook(
        &root,
        &RepositoryRequest::Push(PushRequest {
            worktree: root.clone(),
            branch: branch.clone(),
            target: PushTarget::SetUpstream {
                remote: "origin".into(),
                remote_branch: branch,
            },
        }),
    );
    // As here: a push that is cut off may have reached the remote.
    assert!(
        matches!(
            reply,
            RepositoryReply::Push(
                PushOutcome::NotPushed { .. } | PushOutcome::OutcomeUnknown { .. }
            )
        ),
        "{reply:?}"
    );
    assert!(git_output(&root, &["ls-remote", "origin"]).is_empty());
}

/// A commit behind another's hooks is cancelled where it waits, and Git never
/// starts.
#[cfg(target_os = "linux")]
#[test]
fn a_change_cancelled_while_it_waits_for_another_never_starts() {
    let (_directory, root) = checkout_behind_hook("pre-commit");
    let lock = mutation_lock(root.clone());
    let other = lock.lock().unwrap();
    let request = serde_json::to_string(&commit_in(&root)).unwrap();
    let cancellation = CancellationToken::new();
    std::thread::scope(|scope| {
        let changing = scope.spawn(|| change(&request, BootInstant::now(), &cancellation));
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(!changing.is_finished(), "it waits for the other change");
        cancellation.cancel();
        let ended = eventually(|| changing.is_finished());
        // Lets one that did wait finish, so the test fails rather than hangs.
        drop(other);
        assert!(changing.join().unwrap().is_err());
        assert!(ended);
    });
    assert!(!root.join(".git/pids").exists());
}

/// Stopping a discard half way could lose what it has yet to save.
#[test]
fn only_a_change_that_can_be_stopped_is_made_this_way() {
    let request = serde_json::to_string(&RepositoryRequest::Unstage(
        cagents::repository::UnstageRequest {
            worktree: "/srv".into(),
            selection: Vec::new(),
        },
    ))
    .unwrap();
    let refused = change(&request, BootInstant::now(), &CancellationToken::new()).unwrap_err();
    assert!(crate::predates_request(&refused), "{refused}");
}

/// What Git and a person see of the checkout at `root`.
fn state_of(root: &std::path::Path) -> Vec<Vec<u8>> {
    let mut state: Vec<_> = [
        &["rev-parse", "HEAD"][..],
        &["ls-files", "--stage"],
        &["ls-files", "--others"],
        &["rev-parse", "refs/stash"],
    ]
    .map(|arguments| git_output(root, arguments))
    .into();
    state.extend(["notes", "draft"].map(|name| std::fs::read(root.join(name)).unwrap()));
    state
}

/// A checkout with work of every kind that a change could take, and each such
/// change, by what a person knows it as.
fn changes_of_a_checkout(root: &std::path::Path) -> Vec<(&'static str, RepositoryRequest)> {
    use cagents::repository::{
        CommitRequest, DiscardRequest, IndexPatchRequest, Oid, OperationKind, PathSelection,
        RepoPath, StageRequest, UnstageRequest,
    };

    git_output(root, &["init", "-q", "--template="]);
    for (name, value) in [
        ("user.name", "Test"),
        ("user.email", "test@example.invalid"),
        ("commit.gpgsign", "false"),
    ] {
        git_output(root, &["config", name, value]);
    }
    std::fs::write(root.join("notes"), "committed\n").unwrap();
    git_output(root, &["add", "notes"]);
    git_output(root, &["commit", "-qm", "first"]);
    std::fs::write(root.join("notes"), "put aside\n").unwrap();
    git_output(root, &["stash", "-q"]);
    let stash = String::from_utf8(git_output(root, &["rev-parse", "refs/stash"])).unwrap();
    let stash = Oid::parse(stash.trim()).unwrap();

    let notes = || vec![PathSelection::new(RepoPath::parse("notes").unwrap())];
    let discard = DiscardRequest {
        worktree: root.to_owned(),
        tracked: notes(),
        untracked: vec![RepoPath::parse("draft").unwrap()],
        confirmed: true,
    };
    std::fs::write(root.join("notes"), "older work\n").unwrap();
    std::fs::write(root.join("draft"), "older draft\n").unwrap();
    let discarded = RepositoryRequest::DiscardUndoably(discard.clone());
    let reply = repository(discarded, usize::MAX, None, BootInstant::now(), None).unwrap();
    let recovery = serde_json::from_str::<RepositoryReply>(&reply)
        .unwrap()
        .into_discarded()
        .unwrap()
        .recovery
        .unwrap();

    std::fs::write(root.join("notes"), "staged\n").unwrap();
    git_output(root, &["add", "notes"]);
    std::fs::write(root.join("notes"), "newer work\n").unwrap();
    std::fs::write(root.join("draft"), "newer draft\n").unwrap();

    let worktree = root.to_owned();
    let stage = StageRequest {
        worktree: worktree.clone(),
        selection: notes(),
    };
    vec![
        ("stage", RepositoryRequest::Stage(stage.clone())),
        (
            "mark resolved",
            RepositoryRequest::StageWithConflictMarkers(stage),
        ),
        (
            "unstage",
            RepositoryRequest::Unstage(UnstageRequest {
                worktree: worktree.clone(),
                selection: notes(),
            }),
        ),
        (
            "stage a hunk",
            RepositoryRequest::ApplyIndexPatch(IndexPatchRequest {
                worktree: worktree.clone(),
                path: RepoPath::parse("notes").unwrap(),
                index: "staged\n".into(),
                hunks: "@@ -1 +1 @@\n-staged\n+newer work\n".into(),
                worktree_text: Some("newer work\n".into()),
            }),
        ),
        ("discard", RepositoryRequest::Discard(discard.clone())),
        (
            "discard with undo",
            RepositoryRequest::DiscardUndoably(discard),
        ),
        (
            "undo a discard",
            RepositoryRequest::RestoreDiscarded {
                worktree: worktree.clone(),
                recovery,
            },
        ),
        (
            "commit",
            RepositoryRequest::Commit {
                request: CommitRequest {
                    worktree: worktree.clone(),
                    message: "second".into(),
                },
                amend: false,
                amends: None,
                shown: None,
            },
        ),
        (
            "abort",
            RepositoryRequest::Abort {
                worktree: worktree.clone(),
                kind: OperationKind::Merge,
            },
        ),
        (
            "delete a stash",
            RepositoryRequest::DropStash { worktree, stash },
        ),
    ]
}

/// The person went on without it, and has done more work since.
#[test]
fn no_change_is_made_once_its_window_may_have_given_up() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let changes = changes_of_a_checkout(&root);
    let before = state_of(&root);
    let asked = BootInstant::now() - std::time::Duration::from_secs(60);
    for (what, request) in &changes {
        let sent = serde_json::to_string(request).unwrap();
        assert_eq!(
            execute_for_peer(sent, None, asked).unwrap_err(),
            STARTED_TOO_LATE,
            "{what}"
        );
        assert_eq!(state_of(&root), before, "{what}");
    }

    // The same discard, asked for just now.
    let (_, discard) = changes
        .into_iter()
        .find(|(what, _)| *what == "discard")
        .unwrap();
    execute_for_peer(
        serde_json::to_string(&discard).unwrap(),
        None,
        BootInstant::now(),
    )
    .unwrap();
    assert_eq!(std::fs::read(root.join("notes")).unwrap(), b"staged\n");
    assert!(!root.join("draft").exists());
}

/// It came in time, and then waited for another change to the worktree.
#[test]
fn a_discard_that_waited_too_long_for_another_change_is_not_made() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let (_, discard) = changes_of_a_checkout(&root)
        .into_iter()
        .find(|(what, _)| *what == "discard")
        .unwrap();
    let before = state_of(&root);
    // Half a second of the time in which it may start is left.
    let asked = BootInstant::now() - std::time::Duration::from_secs(57);
    let latest = DeadlineExecutor::for_request(&discard, asked)
        .unwrap()
        .latest_start;
    let request = serde_json::to_string(&discard).unwrap();
    let lock = mutation_lock(root.clone());
    let other = lock.lock().unwrap();
    std::thread::scope(|scope| {
        let discarding = scope.spawn(|| execute_for_peer(request, None, asked));
        std::thread::sleep(latest.remaining() + std::time::Duration::from_millis(50));
        let waited = !discarding.is_finished();
        // Lets it end, so the test fails rather than hangs.
        drop(other);
        assert_eq!(discarding.join().unwrap().unwrap_err(), STARTED_TOO_LATE);
        assert!(waited, "it waits for the other change");
    });
    assert_eq!(state_of(&root), before);
}

/// A window's poller keeps one connection, and may be quiet on it for long.
#[test]
fn a_read_is_answered_however_long_its_connection_was_idle() {
    use cagents::repository::SnapshotOptions;

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    git_output(&root, &["init", "-q", "--template="]);
    let asked = BootInstant::now() - std::time::Duration::from_secs(24 * 60 * 60);
    for request in [
        RepositoryRequest::Snapshot {
            worktree: root.clone(),
            options: SnapshotOptions::default(),
            previous: None,
            files: false,
            ignored: false,
        },
        RepositoryRequest::Statuses {
            worktree: root.clone(),
            checkouts: vec![root.clone()],
        },
    ] {
        let request = serde_json::to_string(&request).unwrap();
        let answer = execute_for_peer(request, None, asked);
        assert!(answer.is_ok(), "{answer:?}");
    }
}

#[test]
fn every_change_of_a_checkout_ends_before_its_window_gives_up() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let asked = BootInstant::now();
    let given_up = asked + cagents::control::DEVICE_OPERATION_DEADLINE;
    for (what, request) in changes_of_a_checkout(&root) {
        let limits = DeadlineExecutor::for_request(&request, asked)
            .unwrap_or_else(|| panic!("nothing limits: {what}"));
        assert!(limits.latest_start < limits.deadline, "{what}");
        assert!(limits.deadline < given_up, "{what}");
    }
}

/// A checkout whose remote answers a fetch by writing its process down in
/// `.git/pids` and then nothing, and the fetch of a pull request from it.
#[cfg(target_os = "linux")]
fn review_from_silent_remote() -> (tempfile::TempDir, PathBuf, RepositoryRequest) {
    use cagents::repository::{Oid, PullRequestFetch, ReviewOperation, ValidatedBranchName};
    use std::os::unix::fs::PermissionsExt;

    let directory = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(directory.path()).unwrap();
    let root = base.join("checkout");
    let upstream = base.join("upstream");
    for repository in [&root, &upstream] {
        std::fs::create_dir(repository).unwrap();
        git_output(repository, &["init", "-q", "--template="]);
    }
    let serve = base.join("serve");
    std::fs::write(
        &serve,
        format!(
            "#!/bin/sh\necho $$ > {root}/.git/pids.new\nmv {root}/.git/pids.new {root}/.git/pids\nexec sleep 90\n",
            root = root.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&serve, std::fs::Permissions::from_mode(0o755)).unwrap();
    for (key, value) in [
        ("remote.origin.url", &upstream),
        ("remote.origin.uploadpack", &serve),
    ] {
        git_output(&root, &["config", key, value.to_str().unwrap()]);
    }
    let request = RepositoryRequest::Review {
        worktree: root.clone(),
        operation: ReviewOperation::FetchRange(PullRequestFetch {
            remote: "origin".into(),
            number: 7,
            base_branch: ValidatedBranchName::parse("main").unwrap(),
            base: None,
            head: Oid::parse("a".repeat(40)).unwrap(),
        }),
    };
    (directory, root, request)
}

/// Leaving a review ends its fetch on the device. Meanwhile the checkout's
/// other changes don't wait for it, nor it for them.
#[cfg(target_os = "linux")]
#[test]
fn leaving_a_review_ends_its_fetch_which_holds_nothing_up() {
    use cagents::process::ProcessFailureKind;

    let (_directory, root, request) = review_from_silent_remote();
    let lock = mutation_lock(root.clone());
    let committing = lock.lock().unwrap();
    let reply = cancelled_in_its_hook(&root, &request);
    drop(committing);
    let Err(ReviewFailure::Process(failure)) = reply.into_review().unwrap() else {
        panic!("the fetch was ended");
    };
    assert_eq!(failure.kind, ProcessFailureKind::Cancelled);
}

/// A device's fetch for a review may run as long as one here, for a window
/// that waits for it that long. An older window gives up after two minutes.
#[test]
fn a_reviews_fetch_gets_the_time_it_gets_here() {
    use cagents::device_service::repository_change::REVIEW_FETCH_WITHIN;
    use cagents::repository::{Oid, PullRequestFetch, ReviewOperation, ValidatedBranchName};

    let review = |operation| RepositoryRequest::Review {
        worktree: "/srv/demo".into(),
        operation,
    };
    let fetch = review(ReviewOperation::FetchRange(PullRequestFetch {
        remote: "origin".into(),
        number: 7,
        base_branch: ValidatedBranchName::parse("main").unwrap(),
        base: None,
        head: Oid::parse("a".repeat(40)).unwrap(),
    }));
    assert!(fetch.stoppable());
    assert!(!review(ReviewOperation::Remotes).stoppable());

    let now = BootInstant::now();
    let limits = DeadlineExecutor::for_change(&fetch, now).unwrap();
    assert_eq!(limits.per_command, REVIEW_FETCH_LIMIT);
    assert!(limits.review, "its commands stay confined");
    assert!(limits.deadline > now + REVIEW_FETCH_LIMIT);
    assert!(limits.deadline < now + REVIEW_FETCH_WITHIN);

    let limits = DeadlineExecutor::for_request(&fetch, now).unwrap();
    assert!(limits.deadline < now + cagents::control::DEVICE_OPERATION_DEADLINE);
}
