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
