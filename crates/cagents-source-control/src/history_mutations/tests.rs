use super::*;
use cagents::repository::test_fixture::git::{
    exit, fake_service, git, git_output, launched_failure, oid, service, success,
};
use std::path::PathBuf;

/// `--cleanup=strip` removes every line starting with `core.commentChar`,
/// which is why Git's own default for `-F`/`--file` is `whitespace`: a
/// message that was never shown in an editor has no commentary in it, so
/// a subject like `#42 fix the thing` is content, not a comment.
#[test]
fn commit_sends_the_message_on_stdin_without_stripping_comment_lines() {
    let service = fake_service(Vec::new());
    let command = HistoryMutations::new(&service)
        .commit_command(&CommitRequest {
            worktree: PathBuf::from("/repo"),
            message: "#42 fix the thing\n\nbody\n".into(),
        })
        .unwrap();

    assert_eq!(
        command.arguments,
        vec![
            OsString::from("-C"),
            OsString::from("/repo"),
            OsString::from("-c"),
            OsString::from("core.fsmonitor=false"),
            OsString::from("commit"),
            OsString::from("--file=-"),
            OsString::from("--cleanup=whitespace"),
        ]
    );
    assert_eq!(
        command.stdin.as_deref(),
        Some(&b"#42 fix the thing\n\nbody\n"[..])
    );
    assert!(matches!(
        HistoryMutations::new(&service).commit_command(&CommitRequest {
            worktree: PathBuf::from("/repo"),
            message: "   \n".into(),
        }),
        Err(ValidationError::EmptyCommitMessage)
    ));
}

#[test]
fn commit_without_staged_changes_is_not_created() {
    let service = fake_service(vec![
        // Nothing staged, and no sequencer state waiting to be concluded.
        exit(0, b""),
        success(b".git/MERGE_HEAD\n"),
    ]);
    let outcome = HistoryMutations::new(&service)
        .commit(
            &CommitRequest {
                worktree: PathBuf::from("/repo"),
                message: "subject".into(),
            },
            &CancellationToken::new(),
        )
        .unwrap();

    assert!(matches!(
        outcome,
        CommitOutcome::NotCreated {
            failure: MutationFailure::Rejected { .. }
        }
    ));
    // Nothing beyond the two questions ran: no commit was attempted.
    assert_eq!(service.executor().commands.lock().unwrap().len(), 2);
}

/// A `git commit` that exits 0 made the commit HEAD now names, and that is
/// the end of the question. A `prepare-commit-msg` hook prepending a
/// ticket prefix is the ordinary furniture of a corporate repository, and
/// a message comparison that outranked Git's own exit code reported every
/// commit in one as "git reported success but HEAD names a commit this did
/// not write".
#[test]
fn a_hook_that_rewrote_the_message_does_not_unmake_a_successful_commit() {
    let service = fake_service(vec![
        // Staged changes exist.
        exit(1, b""),
        success(format!("{}\n", oid(1)).as_bytes()),
        // `git commit` succeeded.
        success(b""),
        success(format!("{}\n", oid(2)).as_bytes()),
    ]);
    let outcome = HistoryMutations::new(&service)
        .commit(
            &CommitRequest {
                worktree: PathBuf::from("/repo"),
                message: "subject".into(),
            },
            &CancellationToken::new(),
        )
        .unwrap();

    match outcome {
        CommitOutcome::Created {
            oid: created,
            warnings,
        } => {
            assert_eq!(created, oid(2));
            assert!(warnings.is_empty(), "nothing failed: {warnings:?}");
        }
        other => panic!("expected a created commit, got {other:?}"),
    }
    // No fifth command: the message the hook stored was never read, so no
    // canned answer for it had to exist. Reading it could only produce a
    // worse answer than the one Git already gave.
    assert_eq!(service.executor().commands.lock().unwrap().len(), 4);
}

#[test]
fn commit_that_moved_head_despite_a_failure_is_created_with_a_warning() {
    let service = fake_service(vec![
        // Staged changes exist.
        exit(1, b""),
        success(format!("{}\n", oid(1)).as_bytes()),
        // The commit itself failed, e.g. a cancellation that arrived after
        // `git commit` had already moved the ref.
        exit(1, b""),
        success(format!("{}\n", oid(2)).as_bytes()),
        // The commit at the new HEAD carries this call's message, with the
        // `Change-Id` trailer a `commit-msg` hook is allowed to append.
        success(b"subject\n\nChange-Id: I0\n\0"),
    ]);
    let outcome = HistoryMutations::new(&service)
        .commit(
            &CommitRequest {
                worktree: PathBuf::from("/repo"),
                message: "subject".into(),
            },
            &CancellationToken::new(),
        )
        .unwrap();

    match outcome {
        CommitOutcome::Created {
            oid: created,
            warnings,
        } => {
            assert_eq!(created, oid(2));
            assert_eq!(warnings.len(), 1);
        }
        other => panic!("expected a created commit, got {other:?}"),
    }
    // The message really was consulted, and it was consulted about the
    // commit HEAD moved to: on this path the message is the only evidence
    // of authorship there is, so a version of this that reached the same
    // verdict without asking would be reaching it by assumption.
    let commands = service.executor().commands.lock().unwrap();
    assert_eq!(commands.len(), 5);
    assert!(
        commands[4].arguments.ends_with(&[
            OsString::from("log"),
            OsString::from("--no-show-signature"),
            OsString::from("-z"),
            OsString::from("--max-count=1"),
            OsString::from("--format=%B"),
            OsString::from("--end-of-options"),
            OsString::from(oid(2).as_str()),
        ]),
        "{:?}",
        commands[4].arguments
    );
}

/// The embedded terminals share this worktree and `MutationLocks` cannot
/// exclude them, so HEAD moving while this commit failed may be the user's
/// own `git commit` landing. Claiming that object id attributed a
/// stranger's commit — a stranger's message, a stranger's contents — to
/// this call. Denying it is no better, because the hook that rewrites a
/// message is entitled to make the same evidence disappear for a commit
/// this call did write. Unknown is the only honest answer, and a
/// reconciliation read that fails itself lands in the same place rather
/// than becoming an error.
#[test]
fn a_commit_this_call_did_not_write_is_never_claimed_or_denied() {
    let service = fake_service(vec![
        exit(1, b""),
        success(format!("{}\n", oid(1)).as_bytes()),
        exit(1, b"the hook said no\n"),
        success(format!("{}\n", oid(2)).as_bytes()),
        success(b"someone else's work\n\0"),
    ]);
    let outcome = HistoryMutations::new(&service)
        .commit(
            &CommitRequest {
                worktree: PathBuf::from("/repo"),
                message: "subject".into(),
            },
            &CancellationToken::new(),
        )
        .unwrap();
    assert!(
        matches!(outcome, CommitOutcome::OutcomeUnknown { .. }),
        "got {outcome:?}"
    );

    // The authorship read is a read, and a read never downgrades a
    // mutation that may have completed into a hard error.
    let service = fake_service(vec![
        exit(1, b""),
        success(format!("{}\n", oid(1)).as_bytes()),
        exit(1, b"the hook said no\n"),
        success(format!("{}\n", oid(2)).as_bytes()),
        exit(128, b""),
    ]);
    let outcome = HistoryMutations::new(&service)
        .commit(
            &CommitRequest {
                worktree: PathBuf::from("/repo"),
                message: "subject".into(),
            },
            &CancellationToken::new(),
        )
        .expect("a failed reconciliation read is an outcome, not an error");
    assert!(
        matches!(outcome, CommitOutcome::OutcomeUnknown { .. }),
        "got {outcome:?}"
    );
}

#[test]
fn commit_that_left_head_alone_is_not_created() {
    let service = fake_service(vec![
        exit(1, b""),
        success(format!("{}\n", oid(1)).as_bytes()),
        Err(launched_failure(b"")),
        success(format!("{}\n", oid(1)).as_bytes()),
    ]);
    let outcome = HistoryMutations::new(&service)
        .commit(
            &CommitRequest {
                worktree: PathBuf::from("/repo"),
                message: "subject".into(),
            },
            &CancellationToken::new(),
        )
        .unwrap();

    assert!(matches!(outcome, CommitOutcome::NotCreated { .. }));
}

#[test]
fn commit_is_unknown_when_head_cannot_be_read_afterwards() {
    let service = fake_service(vec![
        exit(1, b""),
        success(format!("{}\n", oid(1)).as_bytes()),
        success(b""),
        // Reconciliation itself failed.
        exit(128, b""),
    ]);
    let outcome = HistoryMutations::new(&service)
        .commit(
            &CommitRequest {
                worktree: PathBuf::from("/repo"),
                message: "subject".into(),
            },
            &CancellationToken::new(),
        )
        .unwrap();

    assert!(matches!(outcome, CommitOutcome::OutcomeUnknown { .. }));
}

#[test]
fn commit_that_reported_success_without_moving_head_is_unknown() {
    let service = fake_service(vec![
        exit(1, b""),
        success(format!("{}\n", oid(1)).as_bytes()),
        success(b""),
        success(format!("{}\n", oid(1)).as_bytes()),
    ]);
    let outcome = HistoryMutations::new(&service)
        .commit(
            &CommitRequest {
                worktree: PathBuf::from("/repo"),
                message: "subject".into(),
            },
            &CancellationToken::new(),
        )
        .unwrap();

    assert!(matches!(
        outcome,
        CommitOutcome::OutcomeUnknown {
            failure: MutationFailure::Rejected { .. }
        }
    ));
}

/// `cleanup_whitespace` reduces a message this service sent by the rule
/// Git already applied to the one it stored, so any divergence makes an
/// identical message compare unequal. Differential against the tool
/// itself, because `git stripspace` with no arguments *is*
/// `--cleanup=whitespace`: it right-trims with Git's own `isspace`, which
/// takes CR but leaves vertical tab and form feed alone.
#[test]
fn cleanup_whitespace_agrees_with_git_stripspace() {
    const MESSAGES: [&str; 8] = [
        "a\r\r\n",
        "subject\r\n\r\n\r\nbody  \t\r\n",
        "  a leading space is kept\n#a comment is kept\n\n",
        "\n\n\nsubject\n\n\n\nbody\n\n\n",
        "a vertical tab \x0b\nand a form feed \x0c\n",
        "\t \t \n",
        "",
        "one line, no newline",
    ];
    for message in MESSAGES {
        let Some(expected) = git_stripspace(message) else {
            eprintln!("skipping: `git` is not available on PATH");
            return;
        };
        assert_eq!(cleanup_whitespace(message), expected, "message {message:?}");
    }
}

/// The real `git stripspace`'s answer, with the trailing newline it always
/// appends removed, or `None` when Git is not installed.
fn git_stripspace(message: &str) -> Option<String> {
    use std::io::Write;

    let mut child = std::process::Command::new("git")
        .arg("stripspace")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .ok()?;
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(message.as_bytes())
        .expect("the message reaches git");
    let output = child.wait_with_output().expect("git stripspace runs");
    assert!(output.status.success(), "git stripspace failed");
    let stdout = String::from_utf8(output.stdout).expect("UTF-8 from a UTF-8 message");
    Some(stdout.strip_suffix('\n').unwrap_or(&stdout).to_owned())
}

#[test]
fn amend_changes_the_message_without_requiring_staged_changes() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    git(root, &["init", "-b", "main"]);
    fs::write(root.join("file.txt"), "original\n").unwrap();
    git(root, &["add", "file.txt"]);
    git(root, &["commit", "-m", "original"]);
    let before = git_output(root, &["rev-parse", "HEAD"]);
    let request = CommitRequest {
        worktree: root.into(),
        message: "New subject\n\nA full description\n".into(),
    };
    let result = HistoryMutations::new(&service())
        .commit_shown(&request, true, None, None, &CancellationToken::new())
        .unwrap();
    assert!(
        matches!(result, CommitOutcome::Created { .. }),
        "{result:?}"
    );
    assert_ne!(git_output(root, &["rev-parse", "HEAD"]), before);
    assert_eq!(
        git_output(root, &["log", "-1", "--format=%B"]).as_slice(),
        b"New subject\n\nA full description\n\n"
    );
    assert_eq!(git_output(root, &["rev-list", "--count", "HEAD"]), b"1\n");
    let repeated = HistoryMutations::new(&service())
        .commit_shown(&request, true, None, None, &CancellationToken::new())
        .unwrap();
    assert!(
        matches!(repeated, CommitOutcome::Created { .. }),
        "{repeated:?}"
    );
}

#[test]
fn amending_keeps_a_wrapped_subject_and_refuses_another_last_commit() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    git(root, &["init", "-b", "main"]);
    let wrapped = "A subject\nover two lines\n\nBody";
    git(root, &["commit", "--allow-empty", "-m", wrapped]);
    let service = service();
    let history = HistoryMutations::new(&service);
    let token = CancellationToken::new();
    let seen = service.resolve_head(root, &token).unwrap().unwrap();
    let message = history.message(root, &seen, &token).unwrap();
    assert_eq!(message.trim_end(), wrapped);

    let request = CommitRequest {
        worktree: root.into(),
        message,
    };
    fs::write(root.join("file.txt"), "original\n").unwrap();
    git(root, &["add", "file.txt"]);
    git(root, &["commit", "-m", "someone else's"]);
    let refused = history
        .commit_shown(&request, true, Some(&seen), None, &token)
        .unwrap();
    assert!(
        matches!(refused, CommitOutcome::NotCreated { .. }),
        "{refused:?}"
    );
    assert_eq!(
        git_output(root, &["log", "-1", "--format=%s"]),
        b"someone else's\n"
    );
    let last = service.resolve_head(root, &token).unwrap().unwrap();
    let amended = history
        .commit_shown(&request, true, Some(&last), None, &token)
        .unwrap();
    assert!(
        matches!(amended, CommitOutcome::Created { .. }),
        "{amended:?}"
    );
    let kept = git_output(root, &["log", "-1", "--format=%B"]);
    assert_eq!(String::from_utf8(kept).unwrap().trim_end(), wrapped);
}

/// A repository with a staged change and a `pre-commit` hook running
/// `script`.
#[cfg(unix)]
fn staged_behind_hook(script: &str) -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    git(root, &["init", "-b", "main"]);
    fs::write(root.join("file.txt"), "original\n").unwrap();
    git(root, &["add", "file.txt"]);
    git(root, &["commit", "-m", "original"]);
    fs::write(root.join("file.txt"), "changed\n").unwrap();
    git(root, &["add", "file.txt"]);
    let hook = root.join(".git/hooks/pre-commit");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    fs::write(&hook, format!("#!/bin/sh\n{script}\n")).unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    directory
}

#[cfg(unix)]
#[test]
fn a_refusing_hook_is_reported_in_its_own_words_and_a_fixed_commit_goes_through() {
    let directory = staged_behind_hook(
        "echo 'lint: file.txt:1 trailing space' >&2; [ ! -e .git/refuse ] || exit 1",
    );
    let root = directory.path();
    fs::write(root.join(".git/refuse"), "").unwrap();
    let request = CommitRequest {
        worktree: root.into(),
        message: "subject".into(),
    };
    let service = service().waits_for_hooks();
    let refused = HistoryMutations::new(&service)
        .commit(&request, &CancellationToken::new())
        .unwrap();
    let CommitOutcome::NotCreated {
        failure: MutationFailure::Process(failure),
    } = refused
    else {
        panic!("{refused:?}");
    };
    assert_eq!(failure.output_lines(), ["lint: file.txt:1 trailing space"]);
    assert!(
        failure.to_string().contains("trailing space"),
        "{failure} must not be a bare exit status"
    );

    fs::remove_file(root.join(".git/refuse")).unwrap();
    let retried = HistoryMutations::new(&service)
        .commit(&request, &CancellationToken::new())
        .unwrap();
    assert!(
        matches!(retried, CommitOutcome::Created { .. }),
        "{retried:?}"
    );
}

#[cfg(unix)]
#[test]
fn a_cancelled_commit_stops_its_hook_and_leaves_the_index_unlocked() {
    let directory = staged_behind_hook(
        "echo $$ > .git/hook-pid.tmp; mv .git/hook-pid.tmp .git/hook-pid\nexec sleep 600",
    );
    let root = directory.path().to_path_buf();
    let before = git_output(&root, &["rev-parse", "HEAD"]);
    let cancellation = CancellationToken::new();
    let committing = std::thread::spawn({
        let (root, cancellation) = (root.clone(), cancellation.clone());
        move || {
            HistoryMutations::new(&service().waits_for_hooks()).commit(
                &CommitRequest {
                    worktree: root,
                    message: "subject".into(),
                },
                &cancellation,
            )
        }
    });
    let started = std::time::Instant::now();
    while !root.join(".git/hook-pid").exists() {
        assert!(!committing.is_finished(), "the hook never ran");
        assert!(started.elapsed() < std::time::Duration::from_secs(60));
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let hook: i32 = fs::read_to_string(root.join(".git/hook-pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    cancellation.cancel();
    let outcome = committing.join().unwrap().unwrap();
    assert!(
        matches!(outcome, CommitOutcome::NotCreated { .. }),
        "{outcome:?}"
    );
    // Its parent is gone, so whoever adopted it may not have reaped it yet.
    #[cfg(target_os = "linux")]
    assert!(
        fs::read_to_string(format!("/proc/{hook}/stat")).map_or(true, |stat| stat.contains(") Z ")),
        "the hook outlived its commit"
    );
    #[cfg(not(target_os = "linux"))]
    let _ = hook;
    assert_eq!(git_output(&root, &["rev-parse", "HEAD"]), before);
    assert!(!root.join(".git/index.lock").exists());
}

/// A window here waits for a hook as long as the user does; anything else
/// asking keeps Git's usual limit.
#[test]
fn only_a_window_that_can_cancel_waits_for_hooks_without_a_limit() {
    let request = CommitRequest {
        worktree: PathBuf::from("/repo"),
        message: "subject".into(),
    };
    let limited = fake_service(Vec::new());
    assert!(
        HistoryMutations::new(&limited)
            .commit_command(&request)
            .unwrap()
            .timeout
            .is_some()
    );
    let waiting = fake_service(Vec::new()).waits_for_hooks();
    assert_eq!(
        HistoryMutations::new(&waiting)
            .commit_command(&request)
            .unwrap()
            .timeout,
        None
    );
}

/// A branch, the one it begins at, and what its one commit has in `file` and
/// whether as a folder at `lib`.
type Step<'a> = (&'a str, &'a str, &'a str, bool);

/// A checkout with an operation that stopped at a conflict in `file`.
struct Stopped {
    directory: tempfile::TempDir,
    kind: OperationKind,
}

impl Stopped {
    /// The last of the commands in `begin` is the one that stops.
    fn new(steps: &[Step], kind: OperationKind, begin: &[&[&str]]) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let work = directory.path().join("work");
        fs::create_dir(&work).unwrap();
        git(&work, &["init", "--quiet", "-b", "start"]);
        git(
            &work,
            &["commit", "--quiet", "--allow-empty", "-m", "start"],
        );
        for (name, parent, content, folder) in steps {
            git(&work, &["checkout", "--quiet", "-b", name, parent]);
            fs::write(work.join("file"), content).unwrap();
            let lib = work.join("lib");
            if lib.is_dir() {
                fs::remove_dir_all(&lib).unwrap();
            } else if lib.exists() {
                fs::remove_file(&lib).unwrap();
            }
            if *folder {
                fs::create_dir(&lib).unwrap();
                fs::write(lib.join("a"), "a\n").unwrap();
            } else {
                fs::write(&lib, "a file\n").unwrap();
            }
            git(&work, &["add", "--all"]);
            git(&work, &["commit", "--quiet", "-m", name]);
        }
        let (last, before) = begin.split_last().unwrap();
        for arguments in before {
            git(&work, arguments);
        }
        let service = service();
        let stopped = service
            .run(
                &service.git_read(&work, last.iter().copied()),
                &CancellationToken::new(),
            )
            .unwrap();
        assert!(!stopped.success, "{last:?} stops at a conflict");
        Self { directory, kind }
    }

    /// Makes the folder at `lib` a repository of its own.
    fn nest(&self) {
        let work = self.work();
        git(&work, &["init", "--quiet", "lib"]);
        git(
            &work.join("lib"),
            &["commit", "--quiet", "--allow-empty", "-m", "nested"],
        );
    }

    fn work(&self) -> PathBuf {
        self.directory.path().join("work")
    }

    /// `run` is refused for the repository at `named`, and goes through once
    /// that is moved away as the refusal says.
    fn refused_until_moved(
        &self,
        named: &str,
        run: impl Fn(&Path) -> Result<MutationOutcome, RepositoryError>,
    ) {
        let work = self.work();
        let head = git_output(&work, &["rev-parse", "HEAD"]);
        let outcome = run(&work).unwrap();
        let MutationOutcome::NotApplied {
            failure: MutationFailure::Rejected { reason },
        } = outcome
        else {
            panic!("{:?}: {outcome:?}", self.kind);
        };
        assert!(
            reason.contains(&format!("could delete {named}, a Git repository")),
            "{reason}"
        );
        assert_eq!(git_output(&work, &["rev-parse", "HEAD"]), head);
        fs::rename(work.join(named), self.directory.path().join("moved")).unwrap();
        let outcome = run(&work).unwrap();
        assert!(
            matches!(outcome, MutationOutcome::Applied { .. }),
            "{:?}: {outcome:?}",
            self.kind
        );
        assert!(work.join("lib").is_file());
        assert_eq!(
            service()
                .operation_kind(&work, &CancellationToken::new())
                .unwrap(),
            None
        );
    }
}

/// Aborting puts back the file that the other side had replaced with a folder.
#[test]
fn an_abort_does_not_delete_a_repository_in_a_folder_it_replaces() {
    let steps = [
        ("base", "start", "base\n", false),
        ("folder", "base", "base\n", true),
        ("side", "folder", "side\n", true),
        ("main", "base", "main\n", false),
    ];
    let cases: [(OperationKind, &[&str]); 4] = [
        (OperationKind::Merge, &["merge", "--no-edit", "side"]),
        (OperationKind::Rebase, &["rebase", "--merge", "side"]),
        (OperationKind::Rebase, &["rebase", "--apply", "side"]),
        // The first of them is committed by the time the second stops.
        (OperationKind::CherryPick, &["cherry-pick", "base..side"]),
    ];
    for (kind, begin) in cases {
        let stopped = Stopped::new(&steps, kind, &[begin]);
        stopped.nest();
        stopped.refused_until_moved("lib/.git", |work| {
            HistoryMutations::new(&service())
                .abort_operation(work, kind, &CancellationToken::new())
                .map(|aborted| aborted.outcome)
        });
    }
}

/// A rebase can only begin without changes, so aborting one resets whatever
/// took a tracked file's place since.
#[test]
fn a_rebase_abort_does_not_delete_a_repository_in_a_file_s_place() {
    let steps = [
        ("base", "start", "base\n", false),
        ("side", "base", "side\n", false),
        ("main", "base", "main\n", false),
    ];
    let kind = OperationKind::Rebase;
    let stopped = Stopped::new(&steps, kind, &[&["rebase", "--merge", "side"]]);
    fs::remove_file(stopped.work().join("lib")).unwrap();
    stopped.nest();
    stopped.refused_until_moved("lib", |work| {
        HistoryMutations::new(&service())
            .abort_operation(work, kind, &CancellationToken::new())
            .map(|aborted| aborted.outcome)
    });
}

/// Going on applies the steps that are left, and one of them has the file.
#[test]
fn a_later_step_does_not_delete_a_repository_in_a_folder_it_replaces() {
    let picked = [
        ("base", "start", "base\n", true),
        ("first", "base", "side\n", true),
        ("side", "first", "side\n", false),
        ("main", "base", "main\n", true),
    ];
    // Reverting them puts back `base`, where `lib` is a file.
    let reverted = [
        ("base", "start", "base\n", false),
        ("folder", "base", "base\n", true),
        ("change", "folder", "change\n", true),
        ("main", "change", "main\n", true),
    ];
    let on_side: &[&str] = &["checkout", "--quiet", "side"];
    let cases: [(OperationKind, &[Step], &[&[&str]]); 4] = [
        (
            OperationKind::CherryPick,
            &picked,
            &[&["cherry-pick", "base..side"]],
        ),
        (
            OperationKind::Revert,
            &reverted,
            &[&["revert", "--no-edit", "change", "folder"]],
        ),
        (
            OperationKind::Rebase,
            &picked,
            &[on_side, &["rebase", "--merge", "main"]],
        ),
        (
            OperationKind::Rebase,
            &picked,
            &[on_side, &["rebase", "--apply", "main"]],
        ),
    ];
    for (kind, steps, begin) in cases {
        for skip in [false, true] {
            let stopped = Stopped::new(steps, kind, begin);
            stopped.nest();
            let work = stopped.work();
            if skip {
                git(&work, &["checkout", "--ours", "--", "file"]);
            } else {
                fs::write(work.join("file"), "resolved\n").unwrap();
            }
            git(&work, &["add", "file"]);
            stopped.refused_until_moved("lib/.git", |work| {
                let service = service();
                let history = HistoryMutations::new(&service);
                let cancel = CancellationToken::new();
                if skip {
                    history.skip_operation(work, kind, &cancel)
                } else {
                    history.continue_operation(work, kind, None, None, &cancel)
                }
            });
        }
    }
}

/// Stops where this side and the other both changed the submodule at `lib`,
/// this one to `ours`.
fn stopped_at_submodule(kind: OperationKind, ours: &[&[&str]]) -> Stopped {
    const FIRST: &str = "160000,1111111111111111111111111111111111111111,lib";
    const SECOND: &str = "160000,2222222222222222222222222222222222222222,lib";
    let mut begin: Vec<&[&str]> = vec![
        &["checkout", "--quiet", "-b", "base", "start"],
        &["update-index", "--add", "--cacheinfo", FIRST],
        &["commit", "--quiet", "-m", "base"],
        &["checkout", "--quiet", "-b", "side"],
        &["update-index", "--cacheinfo", SECOND],
        &["commit", "--quiet", "-m", "side"],
    ];
    let (from, stops): (&[&str], &[&str]) = match kind {
        OperationKind::Revert => (
            &["checkout", "--quiet", "-b", "main", "side"],
            &["revert", "--no-edit", "side"],
        ),
        OperationKind::CherryPick => (
            &["checkout", "--quiet", "-b", "main", "base"],
            &["cherry-pick", "side"],
        ),
        _ => (
            &["checkout", "--quiet", "-b", "main", "base"],
            &["merge", "--no-edit", "side"],
        ),
    };
    begin.push(from);
    begin.extend(ours);
    begin.push(&["commit", "--quiet", "-m", "main"]);
    begin.push(stops);
    Stopped::new(&[("file", "start", "base\n", false)], kind, &begin)
}

/// Git moves this side's file aside for the submodule, and aborting puts it
/// back.
#[test]
fn an_abort_does_not_delete_a_submodule_in_conflict_with_a_file() {
    for kind in [
        OperationKind::Merge,
        OperationKind::CherryPick,
        OperationKind::Revert,
    ] {
        let stopped = stopped_at_submodule(
            kind,
            &[
                &["rm", "--quiet", "--cached", "lib"],
                &["checkout", "--quiet", "file", "--", "lib"],
            ],
        );
        stopped.nest();
        stopped.refused_until_moved("lib", |work| {
            HistoryMutations::new(&service())
                .abort_operation(work, kind, &CancellationToken::new())
                .map(|aborted| aborted.outcome)
        });
    }
}

/// Git leaves the submodule's folder as it is then.
#[test]
fn an_abort_goes_through_where_both_sides_moved_a_submodule() {
    const THIRD: &str = "160000,3333333333333333333333333333333333333333,lib";
    for kind in [
        OperationKind::Merge,
        OperationKind::CherryPick,
        OperationKind::Revert,
    ] {
        let stopped = stopped_at_submodule(kind, &[&["update-index", "--cacheinfo", THIRD]]);
        stopped.nest();
        let work = stopped.work();
        let outcome = HistoryMutations::new(&service())
            .abort_operation(&work, kind, &CancellationToken::new())
            .unwrap()
            .outcome;
        assert!(
            matches!(outcome, MutationOutcome::Applied { .. }),
            "{kind:?}: {outcome:?}"
        );
        assert!(work.join("lib/.git").exists());
    }
}

/// Git kept the folder when it applied the step it stopped at, and no later
/// step touches it.
#[test]
fn going_on_does_not_ask_about_the_folder_that_the_stopped_step_would_replace() {
    let steps = [
        ("base", "start", "base\n", true),
        ("first", "base", "base\n", false),
        ("side", "first", "side\n", false),
    ];
    let begin: [&[&str]; 4] = [
        &["checkout", "--quiet", "-b", "main", "base"],
        &["mv", "lib/a", "lib/b"],
        &["commit", "--quiet", "-m", "main"],
        &["cherry-pick", "base..side"],
    ];
    let kind = OperationKind::CherryPick;
    for skip in [false, true] {
        let stopped = Stopped::new(&steps, kind, &begin);
        stopped.nest();
        let work = stopped.work();
        // Resolves every conflict in favour of this side.
        git(&work, &["read-tree", "HEAD"]);
        let service = service();
        let history = HistoryMutations::new(&service);
        let cancel = CancellationToken::new();
        let outcome = if skip {
            history.skip_operation(&work, kind, &cancel)
        } else {
            fs::write(work.join("resolved"), "resolved\n").unwrap();
            git(&work, &["add", "resolved"]);
            history.continue_operation(&work, kind, None, None, &cancel)
        }
        .unwrap();
        assert!(
            matches!(outcome, MutationOutcome::Applied { .. }),
            "{outcome:?}"
        );
        assert_eq!(service.operation_kind(&work, &cancel).unwrap(), None);
        assert_eq!(fs::read_to_string(work.join("file")).unwrap(), "side\n");
        assert!(work.join("lib/.git").exists());
    }
}

fn path(name: &str) -> cagents::repository::RepoPath {
    cagents::repository::RepoPath::parse(name).unwrap()
}

/// Sets up a checkout stopped at a conflict in `conflict.txt`, with an
/// auto-merged `auto.txt` and clean unrelated files outside the conflict.
fn conflicted_checkout(kind: OperationKind, begin: &[&str]) -> tempfile::TempDir {
    let directory = tempfile::tempdir().unwrap();
    let work = directory.path();
    git(work, &["init", "--quiet", "-b", "main"]);
    for (name, content) in [
        ("conflict.txt", "base\n"),
        ("auto.txt", "base\n"),
        ("staged.txt", "base\n"),
        ("unstaged.txt", "base\n"),
        ("staged_del.txt", "base\n"),
        ("unstaged_del.txt", "base\n"),
    ] {
        fs::write(work.join(name), content).unwrap();
    }
    git(work, &["add", "--all"]);
    git(work, &["commit", "--quiet", "-m", "base"]);

    git(work, &["checkout", "--quiet", "-b", "side"]);
    fs::write(work.join("conflict.txt"), "side\n").unwrap();
    fs::write(work.join("auto.txt"), "side auto\n").unwrap();
    git(work, &["add", "--all"]);
    git(work, &["commit", "--quiet", "-m", "side"]);

    git(work, &["checkout", "--quiet", "main"]);
    fs::write(work.join("conflict.txt"), "main\n").unwrap();
    fs::write(work.join("main_only.txt"), "main only\n").unwrap();
    git(work, &["add", "--all"]);
    git(work, &["commit", "--quiet", "-m", "main"]);

    let svc = service();
    let stopped = svc
        .run(
            &svc.git_read(work, begin.iter().copied()),
            &CancellationToken::new(),
        )
        .unwrap();
    assert!(!stopped.success, "{kind:?} ({begin:?}) stops at a conflict");
    assert_eq!(
        svc.operation_kind(work, &CancellationToken::new()).unwrap(),
        Some(kind)
    );
    directory
}

/// Aborting a rebase, merge, or cherry-pick saves a `refs/cagents/snapshots/`
/// snapshot first, and restoring it brings back staged and unstaged edits to
/// files outside the conflict without re-introducing the aborted operation.
#[test]
fn aborting_rebase_merge_and_cherry_pick_restores_staged_and_unstaged_edits() {
    let cases: [(OperationKind, &[&str]); 4] = [
        (OperationKind::Rebase, &["rebase", "--merge", "side"]),
        (OperationKind::Rebase, &["rebase", "--apply", "side"]),
        (OperationKind::Merge, &["merge", "--no-edit", "side"]),
        (OperationKind::CherryPick, &["cherry-pick", "side"]),
    ];
    for (kind, begin) in cases {
        let directory = conflicted_checkout(kind, begin);
        let work = directory.path();
        fs::write(work.join("staged.txt"), "user staged\n").unwrap();
        git(work, &["add", "staged.txt"]);
        fs::write(work.join("unstaged.txt"), "user unstaged\n").unwrap();
        fs::write(work.join("staged_new.txt"), "user staged new\n").unwrap();
        git(work, &["add", "staged_new.txt"]);
        git(work, &["rm", "--quiet", "staged_del.txt"]);
        fs::remove_file(work.join("unstaged_del.txt")).unwrap();
        fs::write(work.join("untracked.txt"), "user untracked\n").unwrap();

        let svc = service();
        let history = HistoryMutations::new(&svc);
        let cancel = CancellationToken::new();
        let aborted = history.abort_operation(work, kind, &cancel).unwrap();
        assert!(
            matches!(aborted.outcome, MutationOutcome::Applied { .. }),
            "{kind:?}: {:?}",
            aborted.outcome
        );
        let snapshot = aborted.snapshot.expect("abort saves a snapshot");
        assert!(
            snapshot
                .refname
                .starts_with(cagents::worktree_content::SNAPSHOT_REFS),
            "{kind:?}: {}",
            snapshot.refname
        );
        // This backend records nothing after merging that dates `AUTO_MERGE`,
        // so its own `main_only.txt` and `conflict.txt` are saved too.
        let own_changes_known = !begin.contains(&"--apply");
        if own_changes_known {
            assert_eq!(aborted.restorable_files, 5, "{kind:?}");
            assert_eq!(aborted.conflicted, []);
        } else {
            assert_eq!(aborted.restorable_files, 6);
            assert_eq!(aborted.conflicted, [path("conflict.txt")]);
        }
        assert_eq!(svc.operation_kind(work, &cancel).unwrap(), None);
        // Confirm Git's abort threw away the staged edits before restore runs.
        assert_eq!(
            fs::read_to_string(work.join("staged.txt")).unwrap(),
            "base\n"
        );
        assert!(!work.join("staged_new.txt").exists());
        if kind == OperationKind::Rebase {
            assert_eq!(
                fs::read_to_string(work.join("unstaged.txt")).unwrap(),
                "base\n"
            );
        }

        let restored = history
            .restore_abort_snapshot(work, &snapshot.refname, &cancel)
            .unwrap();
        assert!(
            match &restored {
                MutationOutcome::Applied { .. } => own_changes_known,
                MutationOutcome::PartiallyApplied { failures, .. } =>
                    !own_changes_known && failures[0].to_string().contains("Left out conflict.txt"),
                _ => false,
            },
            "{kind:?}: {restored:?}"
        );
        assert_eq!(
            fs::read_to_string(work.join("staged.txt")).unwrap(),
            "user staged\n"
        );
        assert_eq!(git_output(work, &["show", ":staged.txt"]), b"user staged\n");
        assert_eq!(
            fs::read_to_string(work.join("unstaged.txt")).unwrap(),
            "user unstaged\n"
        );
        assert_eq!(git_output(work, &["show", ":unstaged.txt"]), b"base\n");
        assert_eq!(
            fs::read_to_string(work.join("staged_new.txt")).unwrap(),
            "user staged new\n"
        );
        assert_eq!(
            git_output(work, &["show", ":staged_new.txt"]),
            b"user staged new\n"
        );
        assert!(!work.join("staged_del.txt").exists());
        assert!(!work.join("unstaged_del.txt").exists());
        assert_eq!(git_output(work, &["show", ":unstaged_del.txt"]), b"base\n");
        assert_eq!(
            fs::read_to_string(work.join("untracked.txt")).unwrap(),
            "user untracked\n"
        );
        // The aborted operation's own files stay cleanly reverted.
        assert_eq!(
            fs::read_to_string(work.join("conflict.txt")).unwrap(),
            "main\n"
        );
        assert_eq!(fs::read_to_string(work.join("auto.txt")).unwrap(), "base\n");
    }
}

/// When saving the pre-abort snapshot fails, aborting refuses and leaves the
/// operation, HEAD, index, and working files completely untouched.
#[test]
fn aborting_changes_nothing_when_the_snapshot_fails() {
    let cases: [(OperationKind, &[&str]); 3] = [
        (OperationKind::Rebase, &["rebase", "--merge", "side"]),
        (OperationKind::Merge, &["merge", "--no-edit", "side"]),
        (OperationKind::CherryPick, &["cherry-pick", "side"]),
    ];
    for (kind, begin) in cases {
        let directory = conflicted_checkout(kind, begin);
        let work = directory.path();
        fs::write(work.join("staged.txt"), "user staged\n").unwrap();
        git(work, &["add", "staged.txt"]);
        fs::write(work.join("unstaged.txt"), "user unstaged\n").unwrap();

        // A file at `refs/cagents/snapshots` blocks creating any ref beneath it.
        let refs_cagents = work.join(".git/refs/cagents");
        fs::create_dir_all(&refs_cagents).unwrap();
        fs::write(refs_cagents.join("snapshots"), "").unwrap();

        let head_before = git_output(work, &["rev-parse", "HEAD"]);
        let svc = service();
        let cancel = CancellationToken::new();
        let aborted = HistoryMutations::new(&svc)
            .abort_operation(work, kind, &cancel)
            .unwrap();
        let MutationOutcome::NotApplied {
            failure: MutationFailure::Rejected { reason },
        } = aborted.outcome
        else {
            panic!("{kind:?}: expected rejection, got {:?}", aborted.outcome);
        };
        assert!(reason.contains("snapshot"), "{kind:?}: {reason}");
        assert!(reason.contains("nothing was changed"), "{kind:?}: {reason}");
        assert!(aborted.snapshot.is_none());
        assert_eq!(svc.operation_kind(work, &cancel).unwrap(), Some(kind));
        assert_eq!(git_output(work, &["rev-parse", "HEAD"]), head_before);
        assert_eq!(
            fs::read_to_string(work.join("staged.txt")).unwrap(),
            "user staged\n"
        );
        assert_eq!(git_output(work, &["show", ":staged.txt"]), b"user staged\n");
        assert_eq!(
            fs::read_to_string(work.join("unstaged.txt")).unwrap(),
            "user unstaged\n"
        );
    }
}

/// `in_progress_operation` counts only files touched beyond the operation's
/// own stopped state, not auto-merged or unmodified conflicted files.
#[test]
fn in_progress_operation_counts_changes_beyond_the_operation_s_own() {
    let cases: [(OperationKind, &[&str]); 3] = [
        (OperationKind::Rebase, &["rebase", "--merge", "side"]),
        (OperationKind::Merge, &["merge", "--no-edit", "side"]),
        (OperationKind::CherryPick, &["cherry-pick", "side"]),
    ];
    for (kind, begin) in cases {
        let directory = conflicted_checkout(kind, begin);
        let work = directory.path();
        let svc = service();
        let cancel = CancellationToken::new();

        let operation = svc.in_progress_operation(work, &cancel).unwrap().unwrap();
        assert_eq!(operation.extra_changed_files, 0, "{kind:?}");

        fs::write(work.join("staged.txt"), "user staged\n").unwrap();
        git(work, &["add", "staged.txt"]);
        fs::write(work.join("unstaged.txt"), "user unstaged\n").unwrap();

        let operation = svc.in_progress_operation(work, &cancel).unwrap().unwrap();
        assert_eq!(operation.extra_changed_files, 2, "{kind:?}");
    }
}

/// Restoring an abort snapshot leaves conflicting edits made after the abort
/// untouched while still restoring every non-conflicting file.
#[test]
fn restoring_an_abort_snapshot_does_not_overwrite_edits_made_since() {
    let directory = conflicted_checkout(OperationKind::Rebase, &["rebase", "--merge", "side"]);
    let work = directory.path();
    fs::write(work.join("staged.txt"), "user staged\n").unwrap();
    git(work, &["add", "staged.txt"]);
    fs::write(work.join("unstaged.txt"), "user unstaged\n").unwrap();

    let svc = service();
    let history = HistoryMutations::new(&svc);
    let cancel = CancellationToken::new();
    let aborted = history
        .abort_operation(work, OperationKind::Rebase, &cancel)
        .unwrap();
    let snapshot = aborted.snapshot.expect("abort saves a snapshot");

    fs::write(work.join("unstaged.txt"), "post-abort edit\n").unwrap();

    let outcome = history
        .restore_abort_snapshot(work, &snapshot.refname, &cancel)
        .unwrap();
    let MutationOutcome::PartiallyApplied { paths, failures } = outcome else {
        panic!("expected partial restore, got {outcome:?}");
    };
    assert_eq!(
        paths,
        vec![cagents::repository::RepoPath::parse("staged.txt").unwrap()]
    );
    assert_eq!(
        fs::read_to_string(work.join("staged.txt")).unwrap(),
        "user staged\n"
    );
    assert_eq!(
        fs::read_to_string(work.join("unstaged.txt")).unwrap(),
        "post-abort edit\n"
    );
    let detail = failures[0].to_string();
    assert!(detail.contains("unstaged.txt"), "{detail}");
    assert!(detail.contains(&snapshot.refname), "{detail}");
}

/// Without `AUTO_MERGE`, as `git merge -s resolve` stops, a conflict the user
/// began to resolve can't be told from Git's markers. It is saved and named,
/// and restoring puts back everything else.
#[test]
fn aborting_without_auto_merge_saves_a_begun_resolution_and_names_it() {
    let directory = conflicted_checkout(
        OperationKind::Merge,
        &["merge", "--no-edit", "-s", "resolve", "side"],
    );
    let work = directory.path();
    assert!(!work.join(".git/AUTO_MERGE").exists());
    let begun = "main\nmine too\n=======\nside\n>>>>>>> side\n";
    fs::write(work.join("conflict.txt"), begun).unwrap();
    fs::write(work.join("staged.txt"), "user staged\n").unwrap();
    git(work, &["add", "staged.txt"]);
    fs::write(work.join("unstaged.txt"), "user unstaged\n").unwrap();

    let svc = service();
    let history = HistoryMutations::new(&svc);
    let cancel = CancellationToken::new();
    // `auto.txt`, `conflict.txt` and the two edited here.
    let operation = svc.in_progress_operation(work, &cancel).unwrap().unwrap();
    assert_eq!(operation.extra_changed_files, 4);
    let aborted = history
        .abort_operation(work, OperationKind::Merge, &cancel)
        .unwrap();
    assert!(matches!(aborted.outcome, MutationOutcome::Applied { .. }));
    let snapshot = aborted.snapshot.expect("abort saves a snapshot");
    assert_eq!(aborted.restorable_files, 3);
    assert_eq!(aborted.conflicted, [path("conflict.txt")]);
    let read = |file: &str| fs::read_to_string(work.join(file)).unwrap();
    assert_eq!(read("conflict.txt"), "main\n");
    let saved = format!("{}:conflict.txt", snapshot.refname);
    assert_eq!(git_output(work, &["show", &saved]), begun.as_bytes());

    let restored = history
        .restore_abort_snapshot(work, &snapshot.refname, &cancel)
        .unwrap();
    let MutationOutcome::PartiallyApplied { failures, .. } = restored else {
        panic!("expected the conflict to be left out, got {restored:?}");
    };
    let detail = failures[0].to_string();
    assert!(detail.contains("Left out conflict.txt"), "{detail}");
    assert!(detail.contains(&snapshot.refname), "{detail}");
    assert_eq!(read("staged.txt"), "user staged\n");
    assert_eq!(git_output(work, &["show", ":staged.txt"]), b"user staged\n");
    assert_eq!(read("unstaged.txt"), "user unstaged\n");
    assert_eq!(read("conflict.txt"), "main\n");
}

/// `git stash pop` rewrites `AUTO_MERGE` with the user's changes in it, which
/// then differ from it neither staged nor unstaged.
#[test]
fn edits_stashed_and_popped_while_stopped_are_restored_after_aborting() {
    // Stashing ends the cherry-pick of a single commit.
    let picks: &[&str] = &["cherry-pick", "side", "main"];
    let cases: [(OperationKind, &[&str], bool); 4] = [
        (OperationKind::CherryPick, picks, true),
        (OperationKind::CherryPick, picks, false),
        (OperationKind::Rebase, &["rebase", "--merge", "side"], true),
        (OperationKind::Rebase, &["rebase", "--merge", "side"], false),
    ];
    for (kind, begin, staged) in cases {
        let directory = conflicted_checkout(kind, begin);
        let work = directory.path();
        fs::write(work.join("conflict.txt"), "resolved\n").unwrap();
        fs::write(work.join("staged.txt"), "mine\n").unwrap();
        git(work, &["add", "conflict.txt", "staged.txt"]);
        git(work, &["stash", "--quiet"]);
        if staged {
            git(work, &["stash", "pop", "--quiet", "--index"]);
        } else {
            git(work, &["stash", "pop", "--quiet"]);
        }

        let svc = service();
        let history = HistoryMutations::new(&svc);
        let cancel = CancellationToken::new();
        let operation = svc.in_progress_operation(work, &cancel).unwrap().unwrap();
        assert!(operation.extra_changed_files >= 2, "{kind:?} {staged}");
        let aborted = history.abort_operation(work, kind, &cancel).unwrap();
        assert!(
            matches!(aborted.outcome, MutationOutcome::Applied { .. }),
            "{kind:?} {staged}: {:?}",
            aborted.outcome
        );
        assert_eq!(aborted.restorable_files, operation.extra_changed_files);
        let snapshot = aborted.snapshot.expect("the snapshot is kept");

        let restored = history
            .restore_abort_snapshot(work, &snapshot.refname, &cancel)
            .unwrap();
        assert!(
            matches!(
                restored,
                MutationOutcome::Applied { .. } | MutationOutcome::PartiallyApplied { .. }
            ),
            "{kind:?} {staged}: {restored:?}"
        );
        assert_eq!(
            fs::read_to_string(work.join("staged.txt")).unwrap(),
            "mine\n",
            "{kind:?} {staged}"
        );
        if staged {
            assert_eq!(git_output(work, &["show", ":staged.txt"]), b"mine\n");
        }
    }
}

/// Some strategies write no `AUTO_MERGE` and leave the one an earlier
/// `git stash pop` wrote.
#[test]
fn an_auto_merge_from_before_the_operation_is_not_taken_for_its_own() {
    let directory = conflicted_checkout(OperationKind::CherryPick, &["cherry-pick", "side"]);
    let work = directory.path();
    git(work, &["cherry-pick", "--abort"]);
    fs::write(work.join("unstaged.txt"), "mine\n").unwrap();
    git(work, &["stash", "--quiet"]);
    git(work, &["stash", "pop", "--quiet"]);
    let svc = service();
    let cancel = CancellationToken::new();
    let stopped = svc
        .run(
            &svc.git_read(work, ["cherry-pick", "--strategy=resolve", "side"]),
            &cancel,
        )
        .unwrap();
    assert!(!stopped.success);

    let base = svc
        .operation_base(work, OperationKind::CherryPick, &cancel)
        .unwrap()
        .unwrap();
    assert!(!base.left_by_operation);
    let aborted = HistoryMutations::new(&svc)
        .abort_operation(work, OperationKind::CherryPick, &cancel)
        .unwrap();
    let snapshot = aborted.snapshot.expect("the snapshot is kept");
    let saved = format!("{}:unstaged.txt", snapshot.refname);
    assert_eq!(git_output(work, &["show", &saved]), b"mine\n");
}

/// Git puts files back before it moves `HEAD`, so an abort that fails there
/// has taken the edits and is still stopped.
#[test]
fn an_abort_that_fails_halfway_keeps_the_snapshot() {
    let begin = ["rebase", "--merge", "side"];
    let directory = conflicted_checkout(OperationKind::Rebase, &begin);
    let work = directory.path();
    fs::write(work.join("unstaged.txt"), "mine\n").unwrap();
    let lock = work.join(".git/HEAD.lock");
    fs::write(&lock, "").unwrap();

    let svc = service();
    let history = HistoryMutations::new(&svc);
    let cancel = CancellationToken::new();
    let aborted = history
        .abort_operation(work, OperationKind::Rebase, &cancel)
        .unwrap();
    assert!(
        matches!(aborted.outcome, MutationOutcome::OutcomeUnknown { .. }),
        "{:?}",
        aborted.outcome
    );
    let read = || fs::read_to_string(work.join("unstaged.txt")).unwrap();
    assert_eq!(read(), "base\n", "Git took the edit");
    let snapshot = aborted.snapshot.expect("the snapshot is kept");
    assert_eq!(aborted.restorable_files, 1);

    fs::remove_file(&lock).unwrap();
    git(work, &["rebase", "--abort"]);
    let restored = history
        .restore_abort_snapshot(work, &snapshot.refname, &cancel)
        .unwrap();
    assert!(
        matches!(restored, MutationOutcome::Applied { .. }),
        "{restored:?}"
    );
    assert_eq!(read(), "mine\n");
}

/// What is written after the snapshot isn't in it, so nothing is aborted. The
/// filter stands in for an agent that keeps writing.
#[test]
fn an_abort_is_refused_when_files_change_while_they_are_saved() {
    let begin = ["rebase", "--merge", "side"];
    let directory = conflicted_checkout(OperationKind::Rebase, &begin);
    let work = directory.path();
    git(
        work,
        &["config", "filter.busy.clean", "echo more >>staged.txt; cat"],
    );
    fs::write(
        work.join(".git/info/attributes"),
        "unstaged.txt filter=busy\n",
    )
    .unwrap();
    fs::write(work.join("unstaged.txt"), "mine\n").unwrap();

    let aborted = HistoryMutations::new(&service())
        .abort_operation(work, OperationKind::Rebase, &CancellationToken::new())
        .unwrap();
    let MutationOutcome::NotApplied { failure } = aborted.outcome else {
        panic!("expected a refusal, got {:?}", aborted.outcome);
    };
    assert!(failure.to_string().contains("Files changed"), "{failure}");
    assert_eq!(aborted.snapshot, None);
    assert!(git_output(work, &["for-each-ref", "refs/cagents/"]).is_empty());
    assert!(work.join(".git/rebase-merge").is_dir());
    assert_eq!(
        fs::read_to_string(work.join("unstaged.txt")).unwrap(),
        "mine\n"
    );
}

/// `core.safecrlf` refuses to add a file whose line endings Git would change.
#[test]
fn aborting_saves_line_endings_that_git_warns_about() {
    let begin = ["merge", "--no-edit", "side"];
    let directory = conflicted_checkout(OperationKind::Merge, &begin);
    let work = directory.path();
    git(work, &["config", "core.autocrlf", "input"]);
    git(work, &["config", "core.safecrlf", "true"]);
    fs::write(work.join("unstaged.txt"), "mine\r\n").unwrap();

    let aborted = HistoryMutations::new(&service())
        .abort_operation(work, OperationKind::Merge, &CancellationToken::new())
        .unwrap();
    assert!(
        matches!(aborted.outcome, MutationOutcome::Applied { .. }),
        "{:?}",
        aborted.outcome
    );
    assert_eq!(aborted.restorable_files, 1);
}

/// Replacing a tracked file with a directory and file inside it before
/// aborting is restored cleanly once the aborted file is deleted first.
#[test]
fn restoring_an_abort_snapshot_handles_file_to_directory_replacement() {
    let directory = conflicted_checkout(OperationKind::Rebase, &["rebase", "--merge", "side"]);
    let work = directory.path();
    git(work, &["rm", "--quiet", "staged_del.txt"]);
    fs::create_dir(work.join("staged_del.txt")).unwrap();
    fs::write(work.join("staged_del.txt/nested.txt"), "nested content\n").unwrap();
    git(work, &["add", "staged_del.txt/nested.txt"]);

    let svc = service();
    let history = HistoryMutations::new(&svc);
    let cancel = CancellationToken::new();
    let aborted = history
        .abort_operation(work, OperationKind::Rebase, &cancel)
        .unwrap();
    let snapshot = aborted.snapshot.expect("abort saves a snapshot");
    assert!(work.join("staged_del.txt").is_file());

    let restored = history
        .restore_abort_snapshot(work, &snapshot.refname, &cancel)
        .unwrap();
    assert!(
        matches!(restored, MutationOutcome::Applied { .. }),
        "{restored:?}"
    );
    assert_eq!(
        fs::read_to_string(work.join("staged_del.txt/nested.txt")).unwrap(),
        "nested content\n"
    );
    assert_eq!(
        git_output(work, &["show", ":staged_del.txt/nested.txt"]),
        b"nested content\n"
    );
}

/// A checkout stopped in a rebase onto a branch that deleted `gone.txt`, with
/// an untracked file of the user's in its place.
fn rebase_with_a_file_where_abort_puts_one() -> tempfile::TempDir {
    let directory = tempfile::tempdir().unwrap();
    let work = directory.path();
    git(work, &["init", "--quiet", "-b", "main"]);
    fs::write(work.join("conflict.txt"), "base\n").unwrap();
    fs::write(work.join("gone.txt"), "tracked\n").unwrap();
    git(work, &["add", "--all"]);
    git(work, &["commit", "--quiet", "-m", "base"]);
    git(work, &["checkout", "--quiet", "-b", "side"]);
    fs::write(work.join("conflict.txt"), "side\n").unwrap();
    git(work, &["rm", "--quiet", "gone.txt"]);
    git(work, &["commit", "--quiet", "-am", "side"]);
    git(work, &["checkout", "--quiet", "main"]);
    fs::write(work.join("conflict.txt"), "main\n").unwrap();
    git(work, &["commit", "--quiet", "-am", "main"]);
    let svc = service();
    let begin = svc.git_read(work, ["rebase", "--merge", "side"]);
    assert!(!svc.run(&begin, &CancellationToken::new()).unwrap().success);
    fs::write(work.join("gone.txt"), "mine\n").unwrap();
    directory
}

/// Asserts that aborting `kind` changes nothing and says `reason`.
fn assert_abort_refused(work: &Path, kind: OperationKind, reason: &str) {
    let status = || git_output(work, &["status", "--porcelain", "--ignored", "-z"]);
    let before = status();
    let svc = service();
    let cancel = CancellationToken::new();
    let aborted = HistoryMutations::new(&svc)
        .abort_operation(work, kind, &cancel)
        .unwrap();
    let MutationOutcome::NotApplied { failure } = aborted.outcome else {
        panic!("{kind:?}: expected a refusal, got {:?}", aborted.outcome);
    };
    assert!(failure.to_string().contains(reason), "{kind:?}: {failure}");
    assert_eq!(aborted.snapshot, None);
    assert!(git_output(work, &["for-each-ref", "refs/cagents/"]).is_empty());
    assert_eq!(svc.operation_kind(work, &cancel).unwrap(), Some(kind));
    assert_eq!(status(), before, "{kind:?}");
}

/// Git overwrites ignored files without asking. Those that aren't in its way
/// don't matter.
#[test]
fn an_abort_that_would_overwrite_an_ignored_file_is_refused() {
    let directory = rebase_with_a_file_where_abort_puts_one();
    let work = directory.path();
    fs::write(work.join(".git/info/exclude"), "*.txt\n").unwrap();
    fs::write(work.join("other.txt"), "other\n").unwrap();
    let reason = "would delete gone.txt, which Git doesn't track";
    assert_abort_refused(work, OperationKind::Rebase, reason);
    assert_eq!(fs::read_to_string(work.join("gone.txt")).unwrap(), "mine\n");

    fs::remove_file(work.join("gone.txt")).unwrap();
    let aborted = HistoryMutations::new(&service())
        .abort_operation(work, OperationKind::Rebase, &CancellationToken::new())
        .unwrap();
    assert!(matches!(aborted.outcome, MutationOutcome::Applied { .. }));
}

/// To put a file back in the place of a folder, Git deletes the ignored files
/// in the folder.
#[test]
fn an_abort_that_would_delete_ignored_files_in_a_folder_is_refused() {
    let cases: [(OperationKind, &[&str]); 3] = [
        (OperationKind::Rebase, &["rebase", "--merge", "main"]),
        (OperationKind::Merge, &["merge", "--no-edit", "main"]),
        (OperationKind::CherryPick, &["cherry-pick", "main"]),
    ];
    for (kind, begin) in cases {
        let directory = tempfile::tempdir().unwrap();
        let work = directory.path();
        git(work, &["init", "--quiet", "-b", "main"]);
        fs::write(work.join(".gitignore"), "*.local\n").unwrap();
        fs::write(work.join("cfg"), "base\n").unwrap();
        fs::write(work.join("conflict.txt"), "base\n").unwrap();
        git(work, &["add", "--all"]);
        git(work, &["commit", "--quiet", "-m", "base"]);
        git(work, &["checkout", "--quiet", "-b", "topic"]);
        fs::write(work.join("conflict.txt"), "topic\n").unwrap();
        git(work, &["commit", "--quiet", "-am", "topic"]);
        git(work, &["checkout", "--quiet", "main"]);
        fs::remove_file(work.join("cfg")).unwrap();
        fs::create_dir(work.join("cfg")).unwrap();
        fs::write(work.join("cfg/a"), "a\n").unwrap();
        fs::write(work.join("conflict.txt"), "main\n").unwrap();
        git(work, &["add", "--all"]);
        git(work, &["commit", "--quiet", "-m", "main"]);
        git(work, &["checkout", "--quiet", "topic"]);
        let svc = service();
        let begin = svc.git_read(work, begin.iter().copied());
        assert!(!svc.run(&begin, &CancellationToken::new()).unwrap().success);
        let mine = work.join("cfg/my.local");
        fs::write(&mine, "mine\n").unwrap();

        let reason = "would delete cfg/my.local, which Git doesn't track. Move it away first.";
        assert_abort_refused(work, kind, reason);
        assert_eq!(fs::read(&mine).unwrap(), b"mine\n");
    }
}

/// The snapshot has only what a filter lets into Git. Aborting a rebase also
/// rewrites files that Git sees no change in.
#[test]
fn an_abort_that_would_lose_what_a_filter_leaves_out_is_refused() {
    let cases: [(OperationKind, &[&str], &str); 3] = [
        (
            OperationKind::Rebase,
            &["rebase", "--merge", "side"],
            "unstaged.txt",
        ),
        (
            OperationKind::Merge,
            &["merge", "--no-edit", "side"],
            "auto.txt",
        ),
        (
            OperationKind::CherryPick,
            &["cherry-pick", "side"],
            "auto.txt",
        ),
    ];
    for (kind, begin, name) in cases {
        let directory = conflicted_checkout(kind, begin);
        let work = directory.path();
        git(work, &["config", "filter.strip.clean", "sed /^out/d"]);
        fs::write(work.join(".git/info/attributes"), "*.txt filter=strip\n").unwrap();
        let file = work.join(name);
        let mine = fs::read_to_string(&file).unwrap() + "out mine\n";
        fs::write(&file, &mine).unwrap();

        let reason = format!("a Git filter leaves out of {name}. Move it away first.");
        assert_abort_refused(work, kind, &reason);
        assert_eq!(fs::read_to_string(&file).unwrap(), mine, "{kind:?}");
    }
}

/// A checkout of `topic` stopped by `begin` at its conflict with `side`, both
/// begun at a commit of `conflict.txt` and what `add` makes.
fn stopped_after(begin: &[&str], add: impl FnOnce(&Path)) -> tempfile::TempDir {
    let directory = tempfile::tempdir().unwrap();
    let work = directory.path();
    git(work, &["init", "--quiet", "-b", "main"]);
    add(work);
    fs::write(work.join("conflict.txt"), "base\n").unwrap();
    git(work, &["add", "--all"]);
    git(work, &["commit", "--quiet", "-m", "base"]);
    for branch in ["side", "topic"] {
        git(work, &["checkout", "--quiet", "-b", branch, "main"]);
        fs::write(work.join("conflict.txt"), branch).unwrap();
        git(work, &["commit", "--quiet", "-am", branch]);
    }
    let svc = service();
    let begin = svc.git_read(work, begin.iter().copied());
    assert!(!svc.run(&begin, &CancellationToken::new()).unwrap().success);
    directory
}

/// With `submodule.recurse`, Git resets the files in submodules too, and the
/// snapshot has none of those.
#[test]
fn aborting_leaves_the_files_in_submodules_alone() {
    let cases: [(OperationKind, &[&str]); 3] = [
        (OperationKind::Rebase, &["rebase", "--merge", "side"]),
        (OperationKind::Merge, &["merge", "--no-edit", "side"]),
        (OperationKind::CherryPick, &["cherry-pick", "side"]),
    ];
    for (kind, begin) in cases {
        let source = tempfile::tempdir().unwrap();
        git(source.path(), &["init", "--quiet"]);
        fs::write(source.path().join("lib.txt"), "lib\n").unwrap();
        git(source.path(), &["add", "--all"]);
        git(source.path(), &["commit", "--quiet", "-m", "lib"]);

        let url = source.path().to_str().unwrap();
        let allow = "protocol.file.allow=always";
        let directory = stopped_after(begin, |work| {
            git(
                work,
                &["-c", allow, "submodule", "--quiet", "add", url, "sub"],
            );
        });
        let work = directory.path();
        let svc = service();
        let cancel = CancellationToken::new();
        git(work, &["config", "submodule.recurse", "true"]);
        let mine = work.join("sub/lib.txt");
        fs::write(&mine, "mine\n").unwrap();

        // Aborting neither takes nor saves it.
        let operation = svc.in_progress_operation(work, &cancel).unwrap().unwrap();
        assert_eq!(operation.extra_changed_files, 0, "{kind:?}");
        let aborted = HistoryMutations::new(&svc)
            .abort_operation(work, kind, &cancel)
            .unwrap();
        assert!(
            matches!(aborted.outcome, MutationOutcome::Applied { .. }),
            "{kind:?}: {:?}",
            aborted.outcome
        );
        assert_eq!(fs::read(&mine).unwrap(), b"mine\n", "{kind:?}");
    }
}

/// Git itself refuses to abort over an untracked file it doesn't ignore, and
/// would ask for it only after the snapshot is made.
#[test]
fn an_abort_git_refuses_changes_nothing_and_keeps_no_snapshot() {
    let directory = rebase_with_a_file_where_abort_puts_one();
    let work = directory.path();
    let svc = service();
    let aborted = HistoryMutations::new(&svc)
        .abort_operation(work, OperationKind::Rebase, &CancellationToken::new())
        .unwrap();
    assert!(
        matches!(aborted.outcome, MutationOutcome::NotApplied { .. }),
        "{:?}",
        aborted.outcome
    );
    assert_eq!(aborted.snapshot, None);
    assert!(git_output(work, &["for-each-ref", "refs/cagents/"]).is_empty());
    assert_eq!(fs::read_to_string(work.join("gone.txt")).unwrap(), "mine\n");
    assert!(work.join(".git/rebase-merge").is_dir());
}

/// A snapshot is deleted only where `HEAD` has the same: a conflict resolved to
/// what the base has can't be told from one that nobody touched.
#[test]
fn aborting_keeps_a_snapshot_of_all_that_head_lacks() {
    let directory = conflicted_checkout(OperationKind::Merge, &["merge", "--no-edit", "side"]);
    let work = directory.path();
    let svc = service();
    let history = HistoryMutations::new(&svc);
    let cancel = CancellationToken::new();
    let aborted = history
        .abort_operation(work, OperationKind::Merge, &cancel)
        .unwrap();
    assert!(matches!(aborted.outcome, MutationOutcome::Applied { .. }));
    assert_eq!(aborted.restorable_files, 0);
    assert_eq!(aborted.conflicted, []);
    let snapshot = aborted.snapshot.expect("the snapshot is kept").refname;
    let saved = git_output(work, &["show", &format!("{snapshot}:auto.txt")]);
    assert_eq!(saved, b"side auto\n");
    git(work, &["update-ref", "-d", &snapshot]);

    // Resolved to all that `HEAD` has.
    let begin = svc.git_read(work, ["merge", "--no-edit", "side"]);
    assert!(!svc.run(&begin, &cancel).unwrap().success);
    git(work, &["checkout", "HEAD", "--", "."]);
    let aborted = history
        .abort_operation(work, OperationKind::Merge, &cancel)
        .unwrap();
    assert!(matches!(aborted.outcome, MutationOutcome::Applied { .. }));
    assert_eq!(aborted.snapshot, None);
    assert!(git_output(work, &["for-each-ref", "refs/cagents/"]).is_empty());
}

/// An `AUTO_MERGE` that `git stash pop` left is taken for the operation's own
/// when it has only files that the commit changes too. A resolution to the
/// popped text then doesn't differ from it.
#[test]
fn a_resolution_that_equals_an_old_auto_merge_is_kept() {
    let directory = conflicted_checkout(OperationKind::CherryPick, &["cherry-pick", "side"]);
    let work = directory.path();
    git(work, &["cherry-pick", "--abort"]);
    let file = work.join("conflict.txt");
    fs::write(&file, "mine\n").unwrap();
    git(work, &["stash", "--quiet"]);
    git(work, &["stash", "pop", "--quiet"]);
    git(work, &["checkout", "--quiet", "--", "conflict.txt"]);
    let svc = service();
    let cancel = CancellationToken::new();
    let begin = svc.git_read(work, ["cherry-pick", "--strategy=resolve", "side"]);
    assert!(!svc.run(&begin, &cancel).unwrap().success);
    fs::write(&file, "mine\n").unwrap();
    git(work, &["add", "conflict.txt"]);

    let snapshot = HistoryMutations::new(&svc)
        .abort_operation(work, OperationKind::CherryPick, &cancel)
        .unwrap()
        .snapshot
        .expect("the snapshot is kept")
        .refname;
    let saved = git_output(work, &["show", &format!("{snapshot}:conflict.txt")]);
    assert_eq!(saved, b"mine\n");
}

/// What a rebase that `edit` changed is aborted into, and its snapshot.
fn aborted_rebase(edit: impl FnOnce(&Path)) -> (tempfile::TempDir, String) {
    let directory = conflicted_checkout(OperationKind::Rebase, &["rebase", "--merge", "side"]);
    let work = directory.path();
    edit(work);
    let aborted = HistoryMutations::new(&service())
        .abort_operation(work, OperationKind::Rebase, &CancellationToken::new())
        .unwrap();
    assert!(
        matches!(aborted.outcome, MutationOutcome::Applied { .. }),
        "{:?}",
        aborted.outcome
    );
    let snapshot = aborted.snapshot.expect("the snapshot is kept").refname;
    (directory, snapshot)
}

fn restore(work: &Path, snapshot: &str) -> MutationOutcome {
    HistoryMutations::new(&service())
        .restore_abort_snapshot(work, snapshot, &CancellationToken::new())
        .unwrap()
}

/// A file in conflict that the user replaced with a folder has its conflict in
/// the index beside what is in the folder.
#[test]
fn an_abort_saves_a_folder_staged_in_place_of_a_file_in_conflict() {
    let cases: [(OperationKind, &[&str]); 4] = [
        (OperationKind::Rebase, &["rebase", "--merge", "side"]),
        (OperationKind::Rebase, &["rebase", "--apply", "side"]),
        (OperationKind::Merge, &["merge", "--no-edit", "side"]),
        (OperationKind::CherryPick, &["cherry-pick", "side"]),
    ];
    for (kind, begin) in cases {
        // Both sides changed the file, or only one kept it.
        for deleted in [false, true] {
            let directory = if deleted {
                stopped_at_deleted_file(begin)
            } else {
                stopped_after(begin, |_| {})
            };
            let work = directory.path();
            let before = git_output(work, &["show", "topic:conflict.txt"]);
            let file = work.join("conflict.txt");
            fs::remove_file(&file).unwrap();
            fs::create_dir(&file).unwrap();
            fs::write(file.join("x"), "work\n").unwrap();
            git(work, &["add", "conflict.txt/x"]);

            let aborted = HistoryMutations::new(&service())
                .abort_operation(work, kind, &CancellationToken::new())
                .unwrap();
            let case = format!("{begin:?} {deleted}");
            assert!(
                matches!(aborted.outcome, MutationOutcome::Applied { .. }),
                "{case}: {:?}",
                aborted.outcome
            );
            assert_eq!(fs::read(&file).unwrap(), before, "{case}");
            let snapshot = aborted.snapshot.expect("the snapshot is kept").refname;
            for saved in [&snapshot, &format!("{snapshot}^2")] {
                let saved = git_output(work, &["show", &format!("{saved}:conflict.txt/x")]);
                assert_eq!(saved, b"work\n", "{case}");
            }

            // Either all of it comes back or none, and that is said.
            match restore(work, &snapshot) {
                MutationOutcome::Applied { .. } => {
                    assert_eq!(aborted.conflicted, [], "{case}");
                    assert_eq!(fs::read(file.join("x")).unwrap(), b"work\n", "{case}");
                }
                MutationOutcome::NotApplied { failure } => {
                    assert_eq!(aborted.conflicted, [path("conflict.txt/x")], "{case}");
                    let failure = failure.to_string();
                    assert!(
                        failure.contains("Left out conflict.txt/x, which had conflicts"),
                        "{case}: {failure}"
                    );
                    assert_eq!(fs::read(&file).unwrap(), before, "{case}");
                }
                restored => panic!("{case}: {restored:?}"),
            }
        }
    }
}

/// A checkout of `topic`, which changed a file, stopped by `begin` at its
/// conflict with `side`, which deleted it.
fn stopped_at_deleted_file(begin: &[&str]) -> tempfile::TempDir {
    let directory = tempfile::tempdir().unwrap();
    let work = directory.path();
    git(work, &["init", "--quiet", "-b", "side"]);
    fs::write(work.join("conflict.txt"), "base\n").unwrap();
    fs::write(work.join("other.txt"), "other\n").unwrap();
    git(work, &["add", "--all"]);
    git(work, &["commit", "--quiet", "-m", "base"]);
    git(work, &["checkout", "--quiet", "-b", "topic"]);
    fs::write(work.join("conflict.txt"), "topic\n").unwrap();
    git(work, &["commit", "--quiet", "-am", "topic"]);
    git(work, &["checkout", "--quiet", "side"]);
    git(work, &["rm", "--quiet", "conflict.txt"]);
    git(work, &["commit", "--quiet", "-m", "side"]);
    git(work, &["checkout", "--quiet", "topic"]);
    let svc = service();
    let begin = svc.git_read(work, begin.iter().copied());
    assert!(!svc.run(&begin, &CancellationToken::new()).unwrap().success);
    // `git rebase --apply` leaves the file out of the worktree.
    if !work.join("conflict.txt").exists() {
        fs::write(work.join("conflict.txt"), "topic\n").unwrap();
    }
    directory
}

/// What Git put aside for `--autostash` comes back when aborting, in the place
/// of a file made since.
#[test]
fn an_abort_whose_autostash_meets_another_file_is_refused() {
    let cases: [(OperationKind, &[&str]); 3] = [
        (
            OperationKind::Rebase,
            &["rebase", "--merge", "--autostash", "side"],
        ),
        (
            OperationKind::Rebase,
            &["rebase", "--apply", "--autostash", "side"],
        ),
        (
            OperationKind::Merge,
            &["merge", "--no-edit", "--autostash", "side"],
        ),
    ];
    // Git replaces an ignored file, and keeps the stash for any other.
    let cases = cases.into_iter().flat_map(|(kind, begin)| {
        [
            (kind, begin, "*.local\n", "would delete x.local, which"),
            (
                kind,
                begin,
                "",
                "couldn't put back the changes that Git stashed",
            ),
        ]
    });
    for (kind, begin, exclude, reason) in cases {
        let directory = stopped_after(&["merge", "--no-edit", "side"], |_| {});
        let work = directory.path();
        git(work, &["merge", "--abort"]);
        fs::write(work.join(".git/info/exclude"), exclude).unwrap();
        let file = work.join("x.local");
        fs::write(&file, "put aside\n").unwrap();
        git(work, &["add", "--force", "x.local"]);
        let svc = service();
        let begin = svc.git_read(work, begin.iter().copied());
        assert!(!svc.run(&begin, &CancellationToken::new()).unwrap().success);
        assert!(!file.exists());
        fs::write(&file, "mine\n").unwrap();

        assert_abort_refused(work, kind, reason);
        assert_eq!(fs::read(&file).unwrap(), b"mine\n");

        fs::remove_file(&file).unwrap();
        let aborted = HistoryMutations::new(&svc)
            .abort_operation(work, kind, &CancellationToken::new())
            .unwrap();
        assert!(matches!(aborted.outcome, MutationOutcome::Applied { .. }));
        assert_eq!(fs::read(&file).unwrap(), b"put aside\n");
    }
}

/// Git deletes files it doesn't ignore either, when they are in a folder that
/// has the place of a tracked file.
#[test]
fn an_abort_that_would_delete_a_folder_in_place_of_a_tracked_file_is_refused() {
    for backend in ["--merge", "--apply"] {
        for name in ["x", "n/x"] {
            let directory = stopped_after(&["rebase", backend, "side"], |work| {
                fs::write(work.join("unstaged.txt"), "tracked\n").unwrap();
            });
            let work = directory.path();
            let folder = work.join("unstaged.txt");
            fs::remove_file(&folder).unwrap();
            let mine = folder.join(name);
            fs::create_dir_all(mine.parent().unwrap()).unwrap();
            fs::write(&mine, "mine\n").unwrap();

            let reason = format!("would delete unstaged.txt/{name}, which Git doesn't track.");
            assert_abort_refused(work, OperationKind::Rebase, &reason);
            assert_eq!(fs::read(&mine).unwrap(), b"mine\n");
        }
    }
}

/// The other files of a folder can't come back without the file that replaced
/// it, so they are left out with it.
#[test]
fn a_file_in_place_of_a_folder_with_a_conflict_is_left_out_with_all_of_it() {
    let directory = tempfile::tempdir().unwrap();
    let work = directory.path();
    git(work, &["init", "--quiet", "-b", "side"]);
    let folder = work.join("folder");
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("x"), "base\n").unwrap();
    fs::write(folder.join("y"), "y\n").unwrap();
    git(work, &["add", "--all"]);
    git(work, &["commit", "--quiet", "-m", "base"]);
    git(work, &["checkout", "--quiet", "-b", "topic"]);
    fs::write(folder.join("x"), "topic\n").unwrap();
    git(work, &["commit", "--quiet", "-am", "topic"]);
    git(work, &["checkout", "--quiet", "side"]);
    fs::write(folder.join("x"), "side\n").unwrap();
    git(work, &["commit", "--quiet", "-am", "side"]);
    git(work, &["checkout", "--quiet", "topic"]);
    let svc = service();
    let begin = svc.git_read(work, ["merge", "--no-edit", "side"]);
    assert!(!svc.run(&begin, &CancellationToken::new()).unwrap().success);
    fs::remove_dir_all(&folder).unwrap();
    fs::write(&folder, "mine\n").unwrap();
    git(work, &["add", "folder"]);

    let aborted = HistoryMutations::new(&svc)
        .abort_operation(work, OperationKind::Merge, &CancellationToken::new())
        .unwrap();
    assert!(matches!(aborted.outcome, MutationOutcome::Applied { .. }));
    assert_eq!(aborted.restorable_files, 0);
    assert_eq!(aborted.conflicted, [path("folder")]);
    let snapshot = aborted.snapshot.expect("the snapshot is kept").refname;
    let saved = git_output(work, &["show", &format!("{snapshot}:folder")]);
    assert_eq!(saved, b"mine\n");

    let MutationOutcome::NotApplied { failure } = restore(work, &snapshot) else {
        panic!("expected all of the folder to be left out");
    };
    let failure = failure.to_string();
    assert!(failure.contains("Left out folder, which had"), "{failure}");
    assert_eq!(fs::read(folder.join("x")).unwrap(), b"topic\n");
    assert_eq!(fs::read(folder.join("y")).unwrap(), b"y\n");
}

/// Aborting puts back the file from before the conflict, where a resolution
/// doesn't fit.
#[test]
fn a_resolved_conflict_is_named_and_left_out_of_what_is_restored() {
    for staged in [true, false] {
        let directory = conflicted_checkout(OperationKind::Merge, &["merge", "--no-edit", "side"]);
        let work = directory.path();
        fs::write(work.join("conflict.txt"), "resolved\n").unwrap();
        if staged {
            git(work, &["add", "conflict.txt"]);
        }
        fs::write(work.join("staged.txt"), "user staged\n").unwrap();
        git(work, &["add", "staged.txt"]);
        let aborted = HistoryMutations::new(&service())
            .abort_operation(work, OperationKind::Merge, &CancellationToken::new())
            .unwrap();
        assert_eq!(aborted.restorable_files, 1);
        assert_eq!(aborted.conflicted, [path("conflict.txt")]);
        let snapshot = aborted.snapshot.expect("the snapshot is kept").refname;
        let saved = git_output(work, &["show", &format!("{snapshot}:conflict.txt")]);
        assert_eq!(saved, b"resolved\n");

        let restored = restore(work, &snapshot);
        let MutationOutcome::PartiallyApplied { paths, failures } = restored else {
            panic!("expected the conflict to be left out, got {restored:?}");
        };
        assert_eq!(paths, [path("staged.txt")]);
        let detail = failures[0].to_string();
        assert!(detail.contains("Left out conflict.txt"), "{detail}");
        assert!(!detail.contains("since aborting"), "{detail}");
    }
}

/// Git LFS files are easily larger than the most a command may print.
#[test]
fn restoring_brings_back_a_file_larger_than_a_command_may_print() {
    let large = vec![b'x'; crate::stash::LISTING_LIMIT + 1];
    let (directory, snapshot) = aborted_rebase(|work| {
        fs::write(work.join("unstaged.txt"), &large).unwrap();
        fs::write(work.join("staged.txt"), "user staged\n").unwrap();
    });
    let work = directory.path();
    let restored = restore(work, &snapshot);
    assert!(
        matches!(restored, MutationOutcome::Applied { .. }),
        "{restored:?}"
    );
    assert!(fs::read(work.join("unstaged.txt")).unwrap() == large);
    assert_eq!(fs::read(work.join("staged.txt")).unwrap(), b"user staged\n");
}

/// As when Git LFS no longer has the contents of one file.
#[test]
fn a_file_git_cannot_check_out_does_not_stop_the_others_from_being_restored() {
    let (directory, snapshot) = aborted_rebase(|work| {
        fs::write(work.join("unstaged.txt"), "mine\n").unwrap();
        fs::write(work.join("staged.txt"), "user staged\n").unwrap();
    });
    let work = directory.path();
    git(work, &["config", "filter.lost.smudge", "false"]);
    git(work, &["config", "filter.lost.required", "true"]);
    fs::write(
        work.join(".git/info/attributes"),
        "unstaged.txt filter=lost\n",
    )
    .unwrap();

    let restored = restore(work, &snapshot);
    let MutationOutcome::PartiallyApplied { paths, failures } = restored else {
        panic!("expected a partial restore, got {restored:?}");
    };
    assert_eq!(paths, [path("staged.txt")]);
    let detail = failures[0].to_string();
    assert!(
        detail.contains("Couldn't restore unstaged.txt, which Git can't check out"),
        "{detail}"
    );
    assert_eq!(fs::read(work.join("unstaged.txt")).unwrap(), b"base\n");
    assert_eq!(fs::read(work.join("staged.txt")).unwrap(), b"user staged\n");
}

/// The files are written before Git's index, which another command may hold.
#[test]
fn restoring_while_the_index_is_locked_says_what_is_left_to_do() {
    let (directory, snapshot) = aborted_rebase(|work| {
        fs::write(work.join("staged.txt"), "user staged\n").unwrap();
        git(work, &["add", "staged.txt"]);
    });
    let work = directory.path();
    let lock = work.join(".git/index.lock");
    fs::write(&lock, "").unwrap();

    let restored = restore(work, &snapshot);
    let MutationOutcome::PartiallyApplied { paths, failures } = restored else {
        panic!("expected a partial restore, got {restored:?}");
    };
    assert_eq!(paths, [path("staged.txt")]);
    let detail = failures[0].to_string();
    assert!(detail.contains("not staged as they were"), "{detail}");
    assert_eq!(fs::read(work.join("staged.txt")).unwrap(), b"user staged\n");

    fs::remove_file(&lock).unwrap();
    assert!(matches!(
        restore(work, &snapshot),
        MutationOutcome::Applied { .. }
    ));
    assert_eq!(git_output(work, &["show", ":staged.txt"]), b"user staged\n");
}

/// A tracked folder that the user replaced with a file or a link.
#[test]
fn a_folder_and_what_replaces_it_are_restored_together_or_not_at_all() {
    for (clashes, link) in [(false, false), (false, true), (true, false), (true, true)] {
        let directory = stopped_after(&["rebase", "--merge", "side"], |work| {
            fs::create_dir(work.join("dir")).unwrap();
            fs::write(work.join("dir/a"), "a\n").unwrap();
            fs::write(work.join("dir/b"), "b\n").unwrap();
        });
        let work = directory.path();
        git(work, &["rm", "--quiet", "-r", "dir"]);
        if link {
            std::os::unix::fs::symlink("auto.txt", work.join("dir")).unwrap();
        } else {
            fs::write(work.join("dir"), "mine\n").unwrap();
        }
        git(work, &["add", "dir"]);
        let snapshot = HistoryMutations::new(&service())
            .abort_operation(work, OperationKind::Rebase, &CancellationToken::new())
            .unwrap()
            .snapshot
            .expect("the snapshot is kept")
            .refname;
        assert_eq!(fs::read(work.join("dir/a")).unwrap(), b"a\n");
        if clashes {
            fs::write(work.join("dir/new"), "since\n").unwrap();
        }

        let restored = restore(work, &snapshot);
        let replaced = !work.join("dir").symlink_metadata().unwrap().is_dir();
        assert_eq!(replaced, !clashes, "{restored:?}");
        let staged = git_output(work, &["ls-files", "--", "dir"]);
        if clashes {
            let MutationOutcome::NotApplied { failure } = restored else {
                panic!("expected nothing to be restored, got {restored:?}");
            };
            assert!(failure.to_string().contains("dir"), "{failure}");
            assert_eq!(fs::read(work.join("dir/a")).unwrap(), b"a\n");
            assert_eq!(fs::read(work.join("dir/b")).unwrap(), b"b\n");
            assert_eq!(fs::read(work.join("dir/new")).unwrap(), b"since\n");
            assert_eq!(staged, b"dir/a\ndir/b\n");
        } else {
            assert!(
                matches!(restored, MutationOutcome::Applied { .. }),
                "{restored:?}"
            );
            assert_eq!(staged, b"dir\n");
        }
    }
}

/// Some file systems show every file as executable, or none.
#[test]
fn restoring_heeds_that_git_ignores_file_modes() {
    use std::os::unix::fs::PermissionsExt as _;
    let (directory, snapshot) = aborted_rebase(|work| {
        git(work, &["config", "core.fileMode", "false"]);
        fs::write(work.join("unstaged.txt"), "mine\n").unwrap();
    });
    let work = directory.path();
    let file = work.join("unstaged.txt");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
    let restored = restore(work, &snapshot);
    assert!(
        matches!(restored, MutationOutcome::Applied { .. }),
        "{restored:?}"
    );
    assert_eq!(fs::read(&file).unwrap(), b"mine\n");
    assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o755);
}

/// Files come back as Git checks them out, not as the blobs it stores, and
/// what a filter keeps out of Git is never overwritten.
#[test]
fn restoring_an_abort_snapshot_heeds_line_endings_and_filters() {
    let directory = conflicted_checkout(OperationKind::Rebase, &["rebase", "--merge", "side"]);
    let work = directory.path();
    git(work, &["config", "filter.strip.clean", "sed /^out/d"]);
    fs::write(
        work.join(".git/info/attributes"),
        "staged.txt text eol=crlf\nunstaged.txt filter=strip\n",
    )
    .unwrap();
    fs::write(work.join("staged.txt"), "user staged\r\n").unwrap();
    git(work, &["add", "staged.txt"]);
    assert_eq!(git_output(work, &["show", ":staged.txt"]), b"user staged\n");
    fs::write(work.join("unstaged.txt"), "user unstaged\n").unwrap();

    let svc = service();
    let history = HistoryMutations::new(&svc);
    let cancel = CancellationToken::new();
    let snapshot = history
        .abort_operation(work, OperationKind::Rebase, &cancel)
        .unwrap()
        .snapshot
        .expect("abort saves a snapshot");
    // Git sees no change in this one.
    fs::write(work.join("unstaged.txt"), "base\nout mine\n").unwrap();

    let restored = history
        .restore_abort_snapshot(work, &snapshot.refname, &cancel)
        .unwrap();
    assert!(
        matches!(restored, MutationOutcome::PartiallyApplied { .. }),
        "{restored:?}"
    );
    assert_eq!(
        fs::read(work.join("staged.txt")).unwrap(),
        b"user staged\r\n"
    );
    assert_eq!(
        fs::read(work.join("unstaged.txt")).unwrap(),
        b"base\nout mine\n"
    );
}
