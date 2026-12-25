use super::*;
use cagents::repository::test_fixture::git::{
    exit, fake_service, git, git_output, launched_failure, oid, service, success,
};
use std::{collections::BTreeMap, path::PathBuf};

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
    /// that is moved away as the refusal says. Returns whether a file has the
    /// folder's place then.
    fn refused_until_moved(
        &self,
        named: &str,
        run: impl Fn(&Path) -> Result<MutationOutcome, RepositoryError>,
    ) -> bool {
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
        assert_eq!(
            service()
                .operation_kind(&work, &CancellationToken::new())
                .unwrap(),
            None
        );
        work.join("lib").is_file()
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
        assert!(stopped.refused_until_moved("lib/.git", |work| {
            HistoryMutations::new(&service()).abort_operation(work, kind, &CancellationToken::new())
        }));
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
    let file = stopped.refused_until_moved("lib", |work| {
        HistoryMutations::new(&service()).abort_operation(work, kind, &CancellationToken::new())
    });
    // Deleting it was a change like any other, and is kept.
    assert!(!file);
    assert_eq!(
        git_output(&stopped.work(), &["status", "--porcelain"]),
        b" D lib\n"
    );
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
            let file = stopped.refused_until_moved("lib/.git", |work| {
                let service = service();
                let history = HistoryMutations::new(&service);
                let cancel = CancellationToken::new();
                if skip {
                    history.skip_operation(work, kind, &cancel)
                } else {
                    history.continue_operation(work, kind, None, None, &cancel)
                }
            });
            assert!(file);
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
        assert!(stopped.refused_until_moved("lib", |work| {
            HistoryMutations::new(&service()).abort_operation(work, kind, &CancellationToken::new())
        }));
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
            .unwrap();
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

/// Every operation that can be aborted, and how it is begun on `main` with
/// `side` as the other side.
const BEGUN: [(OperationKind, &[&str]); 6] = [
    (OperationKind::Merge, &["merge", "--no-edit", "side"]),
    (OperationKind::CherryPick, &["cherry-pick", "side"]),
    // The first of them is committed by the time the second stops.
    (OperationKind::CherryPick, &["cherry-pick", "start..side"]),
    (OperationKind::Revert, &["revert", "--no-edit", "undone"]),
    (OperationKind::Rebase, &["rebase", "--merge", "side"]),
    (OperationKind::Rebase, &["rebase", "--apply", "side"]),
];

/// What the operations change themselves, apart from the two files of which
/// one is in conflict.
const CHANGED_BY_THEM: [&str; 3] = [".gitignore", "env", "picked"];

/// A checkout where `begin` stopped at a conflict in `conflicted` after it
/// changed `merged` without one. `side` has also stopped tracking `env`, which
/// it ignores. Nothing touched the other files.
fn stopped_at_conflict(begin: &[&str]) -> tempfile::TempDir {
    stopped_after(begin, |_| {})
}

/// The same, where `prepare` ran just before the operation began.
fn stopped_after(begin: &[&str], prepare: impl Fn(&Path)) -> tempfile::TempDir {
    let directory = tempfile::tempdir().unwrap();
    let work = directory.path();
    let commit = |files: &[(&str, &str)], name: &str| {
        for (file, content) in files {
            fs::write(work.join(file), content).unwrap();
        }
        git(work, &["add", "--all"]);
        git(work, &["commit", "--quiet", "-m", name]);
    };
    git(work, &["init", "--quiet", "-b", "start"]);
    // Git stores such a file without the lines that begin with "output".
    git(work, &["config", "filter.strip.clean", "sed /^output/d"]);
    let mut files = vec![
        (
            ".gitattributes",
            "merged filter=strip\nnotebook filter=strip\n",
        ),
        ("conflicted", "base\n"),
        ("env", "tracked\n"),
        ("folder/a", "base\n"),
        ("folder/b", "base\n"),
        ("merged", "1\n2\n3\n4\n5\n6\n7\n8\n9\n"),
    ];
    files.extend(
        ["both", "gone", "notebook", "removed", "staged", "unstaged"].map(|file| (file, "base\n")),
    );
    fs::create_dir(work.join("folder")).unwrap();
    commit(&files, "start");
    git(work, &["checkout", "--quiet", "-b", "side"]);
    commit(&[("picked", "picked\n")], "earlier");
    fs::remove_file(work.join("env")).unwrap();
    commit(
        &[
            (".gitignore", "env\n"),
            ("conflicted", "side\n"),
            ("merged", "side\n2\n3\n4\n5\n6\n7\n8\n9\n"),
        ],
        "side",
    );
    git(work, &["checkout", "--quiet", "-b", "main", "start"]);
    commit(
        &[
            ("conflicted", "undone\n"),
            ("merged", "1\n2\n3\n4\n5\n6\n7\n8\nundone\n"),
        ],
        "undone",
    );
    git(work, &["tag", "undone"]);
    commit(&[("conflicted", "main\n")], "main");
    prepare(work);
    let service = service();
    let stopped = service
        .run(
            &service.git_read(work, begin.iter().copied()),
            &CancellationToken::new(),
        )
        .unwrap();
    assert!(!stopped.success, "{begin:?} stops at a conflict");
    directory
}

/// Changes files that the operation has nothing to do with, in every way that
/// Git aborts with.
fn edit_other_files(work: &Path) {
    let write = |file: &str, content: &str| fs::write(work.join(file), content).unwrap();
    write("staged", "staged\n");
    write("both", "staged\n");
    write("new", "new\n");
    git(work, &["add", "staged", "both", "new"]);
    git(work, &["rm", "--quiet", "gone"]);
    write("unstaged", "unstaged\n");
    write("notebook", "mine\noutput\n");
    fs::remove_file(work.join("removed")).unwrap();
}

fn abort(work: &Path, kind: OperationKind) -> MutationOutcome {
    HistoryMutations::new(&service())
        .abort_operation(work, kind, &CancellationToken::new())
        .unwrap()
}

/// Every file below `folder`, by its path there and without what a `.git` has.
/// A link counts with what it leads to.
fn files_below(folder: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut folders = vec![folder.to_owned()];
    while let Some(next) = folders.pop() {
        for found in fs::read_dir(next).unwrap() {
            let path = found.unwrap().path();
            let kind = path.symlink_metadata().unwrap();
            if kind.is_dir() {
                if !path.ends_with(".git") {
                    folders.push(path);
                }
                continue;
            }
            let content = if kind.is_symlink() {
                let target = fs::read_link(&path).unwrap();
                target.into_os_string().into_encoded_bytes()
            } else {
                fs::read(&path).unwrap()
            };
            files.insert(path.strip_prefix(folder).unwrap().to_owned(), content);
        }
    }
    files
}

/// The folders with copies that aborts have left.
fn saved_folders(work: &Path) -> Vec<PathBuf> {
    match fs::read_dir(work.join(".git/cagents-kept")) {
        Ok(folders) => folders.map(|folder| folder.unwrap().path()).collect(),
        Err(_) => Vec::new(),
    }
}

/// What the person is told besides that it is aborted.
fn notices(outcome: &MutationOutcome) -> Vec<&str> {
    let failures = match outcome {
        MutationOutcome::Applied { .. } => return Vec::new(),
        MutationOutcome::PartiallyApplied { failures, .. } => failures,
        _ => panic!("not aborted: {outcome:?}"),
    };
    failures
        .iter()
        .map(|failure| match failure {
            MutationFailure::Rejected { reason } => reason.as_str(),
            _ => panic!("{failure:?}"),
        })
        .collect()
}

/// Aborts, and checks that each file is either as it was or among copies that
/// the outcome tells of. Returns these copies and what was told.
fn abort_losing_nothing(
    work: &Path,
    kind: OperationKind,
) -> (BTreeMap<PathBuf, Vec<u8>>, Vec<String>) {
    let before = files_below(work);
    let outcome = abort(work, kind);
    let told = notices(&outcome)
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let saved = match saved_folders(work).as_slice() {
        [] => BTreeMap::new(),
        [folder] => {
            let named = folder.display().to_string();
            assert!(told.iter().any(|told| told.contains(&named)), "{told:?}");
            files_below(folder)
        }
        folders => panic!("{folders:?}"),
    };
    let after = files_below(work);
    let own = ["conflicted", "merged"].into_iter().chain(CHANGED_BY_THEM);
    let own = own.map(PathBuf::from).collect::<Vec<_>>();
    for (path, content) in &before {
        assert!(
            own.contains(path)
                || after.get(path) == Some(content)
                || saved.get(&Path::new("files").join(path)) == Some(content),
            "{} is lost: {told:?}",
            path.display()
        );
    }
    (saved, told)
}

/// Aborts where Git refuses to, and checks that nothing has changed.
fn abort_refused_by_git(work: &Path, kind: OperationKind) {
    let state = || {
        (
            git_output(work, &["ls-files", "--stage"]),
            git_output(work, &["rev-parse", "HEAD"]),
            files_below(work),
        )
    };
    let before = state();
    let outcome = abort(work, kind);
    assert!(
        matches!(outcome, MutationOutcome::NotApplied { .. }),
        "{outcome:?}"
    );
    assert_eq!(state(), before);
    assert!(saved_folders(work).is_empty());
}

fn status(work: &Path) -> String {
    String::from_utf8(git_output(work, &["status", "--porcelain"])).unwrap()
}

#[test]
fn an_abort_keeps_changes_to_other_files() {
    for (kind, begin) in BEGUN {
        let directory = stopped_at_conflict(begin);
        let work = directory.path();
        edit_other_files(work);
        // Half of the conflict's resolution is not a change to keep.
        fs::write(work.join("conflicted"), "resolved\n").unwrap();
        git(work, &["add", "conflicted"]);

        let (saved, told) = abort_losing_nothing(work, kind);
        assert!(saved.is_empty() && told.is_empty(), "{begin:?}: {told:?}");
        assert_eq!(
            status(work),
            "M  both\nD  gone\nA  new\n M notebook\n D removed\nM  staged\n M unstaged\n",
            "{begin:?}"
        );
        assert_eq!(
            fs::read_to_string(work.join("conflicted")).unwrap(),
            "main\n"
        );
        assert_eq!(
            git_output(work, &["rev-parse", "HEAD"]),
            git_output(work, &["rev-parse", "main"])
        );
    }
}

/// Git aborts only a rebase then, and would take both changes away.
#[test]
fn an_abort_keeps_a_file_changed_again_after_it_was_staged() {
    for (kind, begin) in BEGUN {
        let directory = stopped_at_conflict(begin);
        let work = directory.path();
        fs::write(work.join("both"), "staged\n").unwrap();
        git(work, &["add", "both"]);
        fs::write(work.join("both"), "unstaged\n").unwrap();

        if kind != OperationKind::Rebase {
            abort_refused_by_git(work, kind);
            continue;
        }
        let (saved, _) = abort_losing_nothing(work, kind);
        assert!(saved.is_empty(), "{begin:?}: {saved:?}");
        assert_eq!(status(work), "MM both\n");
        assert_eq!(git_output(work, &["show", ":both"]), b"staged\n");
    }
}

/// The change sits on top of one that the abort takes back. Git would store
/// the file without one of the lines.
#[test]
fn an_abort_saves_a_change_to_a_file_the_operation_changed() {
    for (kind, begin) in BEGUN {
        let directory = stopped_at_conflict(begin);
        let work = directory.path();
        edit_other_files(work);
        let mut mine = fs::read_to_string(work.join("merged")).unwrap();
        mine.push_str("output precious\nmine\n");
        fs::write(work.join("merged"), &mine).unwrap();
        git(work, &["add", "merged"]);

        let (saved, told) = abort_losing_nothing(work, kind);
        assert_eq!(
            saved,
            BTreeMap::from([(PathBuf::from("files/merged"), mine.into_bytes())]),
            "{begin:?}"
        );
        assert!(
            told[0].starts_with("Your changes to merged aren't in the checkout now."),
            "{told:?}"
        );
        // The others are back all the same.
        assert_eq!(
            status(work),
            "M  both\nD  gone\nA  new\n M notebook\n D removed\nM  staged\n M unstaged\n",
            "{begin:?}"
        );
    }
}

#[test]
fn an_abort_that_cannot_save_other_changes_first_changes_nothing() {
    for (kind, begin) in BEGUN {
        let directory = stopped_at_conflict(begin);
        let work = directory.path();
        edit_other_files(work);
        let state = || {
            (
                status(work),
                git_output(work, &["ls-files", "--stage"]),
                git_output(work, &["rev-parse", "HEAD"]),
                files_below(work),
            )
        };
        let before = state();
        // No folder can be made below a file.
        fs::write(work.join(".git/cagents-kept"), "").unwrap();

        let outcome = abort(work, kind);
        let MutationOutcome::NotApplied {
            failure: MutationFailure::Rejected { reason },
        } = &outcome
        else {
            panic!("{begin:?}: {outcome:?}");
        };
        assert!(reason.contains("nothing was aborted"), "{reason}");
        assert_eq!(state(), before, "{begin:?}");
        assert_eq!(
            service()
                .operation_kind(work, &CancellationToken::new())
                .unwrap(),
            Some(kind)
        );
    }
}

/// Git refuses to write over a file it doesn't track, and still can.
#[test]
fn an_abort_leaves_files_alone_that_git_no_longer_tracks() {
    for (kind, begin) in BEGUN {
        let directory = stopped_at_conflict(begin);
        let work = directory.path();
        git(work, &["rm", "--quiet", "--cached", "unstaged"]);
        fs::write(work.join("unstaged"), "my own\n").unwrap();
        abort_refused_by_git(work, kind);
    }
}

#[test]
fn an_abort_leaves_files_alone_that_are_in_a_file_s_place() {
    for (kind, begin) in BEGUN {
        let directory = stopped_at_conflict(begin);
        let work = directory.path();
        fs::remove_file(work.join("staged")).unwrap();
        fs::create_dir(work.join("staged")).unwrap();
        fs::write(work.join("staged/a"), "staged\n").unwrap();
        git(work, &["add", "--all", "staged"]);
        fs::write(work.join("staged/untracked"), "untracked\n").unwrap();
        abort_refused_by_git(work, kind);
    }
}

/// Git's reset in a rebase takes these away without a word.
#[test]
fn an_abort_loses_nothing_where_files_and_folders_took_each_other_s_place() {
    let folder_for_file = |work: &Path| {
        fs::remove_file(work.join("unstaged")).unwrap();
        fs::create_dir(work.join("unstaged")).unwrap();
        fs::write(work.join("unstaged/a"), "mine\n").unwrap();
    };
    let file_for_folder = |work: &Path| {
        fs::remove_dir_all(work.join("folder")).unwrap();
        fs::write(work.join("folder"), "mine\n").unwrap();
    };
    let link_for_folder = |work: &Path| {
        fs::remove_dir_all(work.join("folder")).unwrap();
        std::os::unix::fs::symlink("staged", work.join("folder")).unwrap();
    };
    let swaps: [(&str, &dyn Fn(&Path)); 3] = [
        ("files/unstaged/a", &folder_for_file),
        ("files/folder", &file_for_folder),
        ("files/folder", &link_for_folder),
    ];
    for (kind, begin) in BEGUN {
        for (copy, swap) in swaps {
            let directory = stopped_at_conflict(begin);
            let work = directory.path();
            swap(work);
            let (saved, _) = abort_losing_nothing(work, kind);
            let copies = saved.keys().map(PathBuf::as_path).collect::<Vec<_>>();
            if kind == OperationKind::Rebase {
                assert_eq!(copies, [Path::new(copy)], "{begin:?}");
            } else {
                assert!(copies.is_empty(), "{begin:?}: {copies:?}");
            }
        }
    }
}

/// Git's record of what the operation left has the unstashed changes too
/// then, so it can't tell them apart.
#[test]
fn an_abort_loses_nothing_that_was_unstashed_during_the_operation() {
    for (kind, begin) in BEGUN {
        let directory = stopped_after(begin, |work| {
            fs::write(work.join("staged"), "stashed\n").unwrap();
            fs::write(work.join("brand new"), "stashed\n").unwrap();
            git(work, &["stash", "--quiet", "--include-untracked"]);
        });
        let work = directory.path();
        fs::write(work.join("conflicted"), "resolved\n").unwrap();
        git(work, &["add", "conflicted"]);
        git(work, &["stash", "pop", "--quiet"]);
        git(work, &["add", "--all"]);

        let (saved, told) = abort_losing_nothing(work, kind);
        for file in ["files/staged", "files/brand new"] {
            assert_eq!(
                saved.get(Path::new(file)).map(Vec::as_slice),
                Some(b"stashed\n".as_slice()),
                "{file} after {begin:?}"
            );
        }
        assert!(told[0].contains("couldn't be told from the"), "{told:?}");
    }
}

/// To Git the file is as it was committed.
#[test]
fn an_abort_keeps_a_change_that_a_filter_hides() {
    for (kind, begin) in BEGUN {
        let directory = stopped_at_conflict(begin);
        let work = directory.path();
        fs::write(work.join("notebook"), "base\noutput\n").unwrap();
        let (saved, _) = abort_losing_nothing(work, kind);
        assert!(saved.is_empty(), "{begin:?}: {saved:?}");
    }
}

#[test]
fn an_abort_keeps_a_change_outside_a_sparse_checkout() {
    for (kind, begin) in BEGUN {
        let directory = stopped_after(begin, |work| {
            let patterns = ["sparse-checkout", "set", "--no-cone", "/*", "!/folder/"];
            git(work, &patterns);
            assert!(!work.join("folder/a").exists());
        });
        let work = directory.path();
        fs::create_dir_all(work.join("folder")).unwrap();
        fs::write(work.join("folder/a"), "mine\n").unwrap();
        let (saved, _) = abort_losing_nothing(work, kind);
        assert!(saved.is_empty(), "{begin:?}: {saved:?}");
    }
}

/// The copies of an abort that was killed are named once, and not while that
/// abort is still running.
#[test]
fn an_abort_names_the_copies_of_one_that_was_cut_short() {
    let (kind, begin) = BEGUN[4];
    let directory = stopped_at_conflict(begin);
    let work = directory.path();
    let folder = |name: &str| {
        let folder = work.join(".git/cagents-kept").join(name);
        fs::create_dir_all(folder.join("files")).unwrap();
        fs::write(folder.join("files/unstaged"), "mine\n").unwrap();
        let checkout = work.canonicalize().unwrap();
        fs::write(
            folder.join("unfinished"),
            checkout.as_os_str().as_encoded_bytes(),
        )
        .unwrap();
        folder
    };
    let (killed, running) = (folder("rebase-killed"), folder("rebase-running"));
    let held = fs::File::open(running.join("unfinished")).unwrap();
    held.lock().unwrap();

    let outcome = abort(work, kind);
    let told = notices(&outcome).join("\n");
    assert!(told.contains("cut short"), "{told}");
    assert!(told.contains(&killed.display().to_string()), "{told}");
    assert!(!told.contains(&running.display().to_string()), "{told}");
    assert_eq!(
        fs::read_to_string(killed.join("files/unstaged")).unwrap(),
        "mine\n"
    );

    let MutationOutcome::NotApplied { failure } = abort(work, kind) else {
        panic!("there is nothing left to abort");
    };
    assert!(!failure.to_string().contains("cut short"), "{failure}");
}

/// Git set changes aside as the merge began, and can't put them back over one
/// made since. It says that it succeeded.
#[test]
fn an_abort_says_that_git_left_changes_in_the_stash() {
    let begin = ["merge", "--autostash", "--no-edit", "side"];
    let set_aside = |work: &Path| {
        fs::write(work.join("both"), "set aside\n").unwrap();
        fs::write(work.join("unstaged"), "set aside\n").unwrap();
    };
    let directory = stopped_after(&begin, set_aside);
    let work = directory.path();
    let outcome = abort(work, OperationKind::Merge);
    assert!(notices(&outcome).is_empty(), "{outcome:?}");
    assert_eq!(status(work), " M both\n M unstaged\n");

    let directory = stopped_after(&begin, set_aside);
    let work = directory.path();
    fs::write(work.join("unstaged"), "during\n").unwrap();
    let (_, told) = abort_losing_nothing(work, OperationKind::Merge);
    assert!(
        told.iter().any(|told| told.contains("your newest stash")),
        "{told:?}"
    );
    assert_eq!(
        git_output(work, &["show", "stash@{0}:both"]),
        b"set aside\n"
    );
}

/// The other side stopped tracking the file, so it is the person's own.
#[test]
fn an_abort_saves_an_ignored_file_in_the_place_of_one_that_was_tracked() {
    for (kind, begin) in BEGUN {
        let directory = stopped_at_conflict(begin);
        let work = directory.path();
        fs::write(work.join("env"), "local\n").unwrap();
        let (saved, _) = abort_losing_nothing(work, kind);
        if kind == OperationKind::Revert {
            // Still tracked there.
            assert!(saved.is_empty(), "{saved:?}");
            assert_eq!(status(work), " M env\n");
        } else {
            assert_eq!(
                saved,
                BTreeMap::from([(PathBuf::from("files/env"), b"local\n".to_vec())]),
                "{begin:?}"
            );
        }
    }
}

/// With this setting Git refuses to store the file.
#[test]
fn an_abort_goes_through_with_line_endings_that_git_would_not_store() {
    for (kind, begin) in BEGUN {
        let directory = stopped_at_conflict(begin);
        let work = directory.path();
        git(work, &["config", "core.autocrlf", "input"]);
        git(work, &["config", "core.safecrlf", "true"]);
        fs::write(work.join("staged"), "one\r\ntwo\n").unwrap();
        let (saved, _) = abort_losing_nothing(work, kind);
        assert!(saved.is_empty(), "{begin:?}: {saved:?}");
    }
}
