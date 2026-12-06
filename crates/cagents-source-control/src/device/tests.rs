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
    let executor = DeadlineExecutor {
        deadline: std::time::Instant::now(),
        per_command: std::time::Duration::from_secs(30),
        stdout_limit: None,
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
        stdout_limit: None,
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

/// A device window's review runs its Git on the device through the daemon's
/// own answer: the pull request's range is fetched into the checkout's
/// private refs, compared and pruned there, and a command it doesn't make
/// is refused before anything runs.
#[test]
fn a_device_runs_a_pull_request_reviews_git_and_nothing_else() {
    use cagents::process::{
        CancellationToken, CommandSpec, ProcessExecutor, ProcessFailure, ProcessFailureKind,
        ProcessOutput, process_failure,
    };
    use cagents::repository::{
        DeviceCommand, Oid, RepositoryReply, RepositoryRequest, RepositoryService,
        ValidatedBranchName,
    };
    use std::{fs, os::unix::fs::symlink};

    /// Asks the daemon, as a window's device executor does, through a link
    /// to the checkout the daemon resolves.
    struct Daemon(std::path::PathBuf);
    impl ProcessExecutor for Daemon {
        fn execute(
            &self,
            spec: &CommandSpec,
            _: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            let request = RepositoryRequest::Command {
                worktree: self.0.clone(),
                command: DeviceCommand::from_spec(spec).unwrap(),
            };
            let answer = execute(serde_json::to_string(&request).unwrap())
                .map_err(|error| process_failure(spec, ProcessFailureKind::Io, &error, true))?;
            let Reply::Repository(encoded) = answer else {
                panic!("a repository request has a repository reply");
            };
            serde_json::from_str::<RepositoryReply>(&encoded)
                .unwrap()
                .into_command()
                .unwrap()
        }
    }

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
    let head = Oid::parse(
        String::from_utf8(git_output(&upstream, &["rev-parse", "feature"]))
            .unwrap()
            .trim(),
    )
    .unwrap();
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
    let alias = root.join("alias");
    symlink(&checkout, &alias).unwrap();

    let git = RepositoryService::new("git", std::sync::Arc::new(Daemon(alias.clone())));
    let cancellation = CancellationToken::new();
    let remotes = git.remotes(&alias, &cancellation).unwrap();
    assert_eq!(remotes[0].name, "origin");
    let range = git
        .fetch_pull_request_range(
            &alias,
            "origin",
            7,
            &ValidatedBranchName::parse("main").unwrap(),
            &head,
            &cancellation,
        )
        .unwrap();
    assert_eq!(range.head, head);
    let entries = git
        .range_diff_entries(&alias, &range.merge_base, &range.head, &cancellation)
        .unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].added_lines, Some(1));
    assert_eq!(
        git_output(
            &checkout,
            &["for-each-ref", "--format=%(refname)", "refs/cagents/pull/"]
        ),
        b"refs/cagents/pull/7/base\nrefs/cagents/pull/7/head\n"
    );
    assert_eq!(
        git.prune_pull_request_refs(&alias, |_| false, &cancellation)
            .unwrap(),
        vec![7]
    );
    assert!(git_output(&checkout, &["for-each-ref", "refs/cagents/"]).is_empty());

    // Another repository on the device, or a command the review doesn't
    // make, is refused without running.
    let refused = |spec: CommandSpec| {
        let failure = Daemon(alias.clone())
            .execute(&spec, &cancellation)
            .unwrap_err();
        assert_eq!(failure.kind, ProcessFailureKind::Spawn, "{failure:?}");
        assert!(!failure.started);
        failure.message
    };
    let message = refused(git.remotes_command(&upstream));
    assert!(message.contains("outside"), "{message}");
    let message = refused(git.git_mutation(&alias, ["config", "core.pager", "touch owned"]));
    assert!(message.contains("refused"), "{message}");
    let pager = std::process::Command::new("git")
        .current_dir(&checkout)
        .args(["config", "--get", "core.pager"])
        .output()
        .unwrap();
    assert!(!pager.status.success() && pager.stdout.is_empty());
}
