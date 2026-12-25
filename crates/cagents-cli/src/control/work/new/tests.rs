use super::*;

fn open(repository: &str, name: &str, kind: ProjectKind) -> ModelProject {
    ModelProject {
        repository: repository.into(),
        name: name.into(),
        kind,
        ordinal: 0,
    }
}

#[test]
fn work_new_takes_a_branch_and_where_to_start_it() {
    let Ok(Cli {
        command:
            TopCommand::Work {
                command: Some(WorkCommand::New(arguments)),
                ..
            },
        ..
    }) = Cli::try_parse_from([
        "cagents",
        "work",
        "new",
        "feature",
        "--base",
        "main",
        "--project",
        "app",
        "--no-setup",
    ])
    else {
        panic!("a branch to make a worktree for");
    };
    assert_eq!(arguments.branch, "feature");
    assert_eq!(arguments.base.as_deref(), Some("main"));
    assert_eq!(arguments.project, Some("app".into()));
    assert!(arguments.no_setup);
    assert!(Cli::try_parse_from(["cagents", "work", "new"]).is_err());
}

/// The files of a project on another computer can't be asked where a path
/// belongs, so its text decides, and the innermost project has it.
#[test]
fn a_project_is_found_by_its_name_its_key_or_a_path_in_it() {
    let projects = [
        open("/code/app/.git", "App", ProjectKind::Git),
        open("/code/app/vendor/lib/.git", "lib", ProjectKind::Git),
        open("/notes", "notes", ProjectKind::Folder),
    ];
    let find = |given: &str| named(&projects, Path::new(given), false);
    let app = Ok(PathBuf::from("/code/app/.git"));
    assert_eq!(find("app"), app);
    assert_eq!(find("/code/app/.git"), app);
    assert_eq!(find("/code/app"), app);
    assert_eq!(find("/code/app/src"), app);
    assert_eq!(
        find("/code/app/vendor/lib/src"),
        Ok("/code/app/vendor/lib/.git".into())
    );
    assert_eq!(
        find("/code/application"),
        Err("No open project contains /code/application".into())
    );
    assert_eq!(find("other"), Err("No open project is named other".into()));
    assert_eq!(find("notes"), Err("notes is not a Git project".into()));
}

#[test]
fn a_branch_with_a_worktree_says_where_it_is() {
    let error = refusal(Refusal::Invalid(ValidationError::BranchCheckedOut {
        branch: "feature".into(),
        path: "/code/app/.worktrees/feature".into(),
        missing: false,
    }));
    assert_eq!(error.kind, "work_new_checked_out");
    assert!(
        error
            .message
            .starts_with("feature is already checked out at /code/app/.worktrees/feature"),
        "{}",
        error.message
    );
    assert_eq!(
        error.details,
        Some(json!({
            "branch": "feature",
            "path": "/code/app/.worktrees/feature",
            "missing": false,
        }))
    );
    let other = refusal(Refusal::Other("Git is missing".into()));
    assert_eq!(
        (other.kind, other.message.as_str(), other.details),
        ("work_new_refused", "Git is missing", None)
    );
}

/// Only a creation known to have done nothing may be tried again blindly.
#[test]
fn a_creation_that_may_have_done_something_is_not_called_failed() {
    let ended = |state| {
        let report = WorktreeOperationReport {
            operation_id: OperationId::new(),
            generation: 1,
            request: None,
            state,
            outcome: None,
            detail: "Git stopped".into(),
            created_at_unix_ms: 0,
        };
        made(report, "feature").map(drop).unwrap_err()
    };
    let error = ended(WorktreeOperationState::NotCreated);
    assert_eq!(error.kind, "work_new_failed");
    assert_eq!(
        error.message,
        "No worktree was created for feature: Git stopped"
    );
    // The journal holds an earlier creation, so this one never began.
    let error = ended(WorktreeOperationState::LeaseConflict);
    assert_eq!(error.kind, "work_new_failed");
    assert!(
        error.message.contains("or its worktree still exists"),
        "{}",
        error.message
    );
    let error = ended(WorktreeOperationState::OutcomeUnknown);
    assert_eq!(error.kind, "work_new_unconfirmed");
    assert!(error.message.contains("work list"), "{}", error.message);
}

/// Once a creation was asked for, only a refusal of that says that nothing
/// was made.
#[test]
fn a_creation_without_a_readable_answer_may_have_made_the_worktree() {
    let remote = |code| ControlError::Remote {
        code,
        message: "Not allowed.".into(),
        retryable: false,
    };
    let refusal = || answer(Err(remote(ProtocolErrorCode::InvalidRequest))).unwrap_err();
    let unsent = ControlError::NotSent(Box::new(remote(ProtocolErrorCode::PermissionDenied)));
    for failure in [refusal(), answer(Err(unsent)).unwrap_err()] {
        let error = interrupted(failure, false);
        assert_eq!(
            (error.kind, error.message.as_str()),
            ("protocol", "Not allowed.")
        );
    }
    let fault = answer(Err(remote(ProtocolErrorCode::Internal))).unwrap_err();
    for (failure, started) in [
        (refusal(), true),
        (fault, false),
        (answer(Ok(Some("nonsense".into()))).unwrap_err(), false),
        (
            answer(Err(ControlError::ConnectionClosed)).unwrap_err(),
            false,
        ),
    ] {
        let error = interrupted(failure, started);
        assert_eq!(error.kind, "work_new_unanswered");
        assert!(
            error.message.contains("The worktree may still be created"),
            "{}",
            error.message
        );
    }
}

#[test]
fn a_failed_setup_on_a_device_is_done_again_there() {
    let run = "`cagents work setup run /wt`";
    assert_eq!(
        set_up_again("No space", run, true),
        format!("No space. The worktree stays. To set it up again, run {run} in a terminal there")
    );
    assert!(set_up_again("No space", run, false).ends_with(run));
}

#[test]
fn untrusted_commands_are_named_with_what_runs_them() {
    let commands = ["pnpm install".to_owned(), "pnpm build".to_owned()];
    let run = "`cagents work setup run /wt`";
    let person = needs_trust(&commands, "/app", run, false, false);
    for part in [
        "\n  pnpm install\n  pnpm build\n",
        "`cagents work setup show --project /app`",
        "`cagents work setup trust --project /app`",
        run,
    ] {
        assert!(person.contains(part), "{person}");
    }
    assert!(!person.contains("Only the person"), "{person}");
    let agent = needs_trust(&commands, "/app", run, false, true);
    assert!(agent.contains("Only the person can trust them"), "{agent}");
    let device = needs_trust(&commands, "/app", run, true, false);
    assert!(device.contains("in a terminal there"), "{device}");
}

/// Copying that failed may have left files behind, which isn't none.
#[test]
fn files_that_may_have_been_copied_are_unknown() {
    let start = || SetupOutcome::of(SetupStatus::Done);
    let lost = answer(Err(ControlError::ConnectionClosed));
    for reply in [lost, Ok(Reply::Trusted)] {
        let (outcome, recipe) = prepared(start(), reply);
        assert_eq!((outcome.status, recipe), (SetupStatus::Failed, None));
        let outcome = json!(outcome);
        for unknown in ["copied", "left_out", "missing"] {
            assert_eq!(outcome[unknown], Value::Null, "{outcome}");
        }
    }

    let preparation = cagents::worktree_setup::SetupPreparation {
        copied: vec![".env".into()],
        command: Some("make".into()),
        ..Default::default()
    };
    let (outcome, recipe) = prepared(start(), Ok(Reply::SetupPrepared(Box::new(preparation))));
    assert_eq!(recipe.as_deref(), Some("make"));
    let outcome = json!(outcome);
    assert_eq!(outcome["copied"], json!([".env"]));
    assert_eq!(outcome["missing"], json!([]));
}

#[test]
fn a_setup_command_that_fails_is_reported_with_what_it_said() {
    let directory = tempfile::tempdir().unwrap();
    let start = || SetupOutcome::of(SetupStatus::Done);
    let done = run(start(), "pwd > here; echo made", directory.path(), false);
    assert_eq!(done.status, SetupStatus::Done);
    assert_eq!(done.stdout.as_deref(), Some("made\n"));
    assert!(directory.path().join("here").is_file());

    let failed = run(start(), "echo why >&2; exit 3", directory.path(), false);
    assert_eq!(failed.status, SetupStatus::Failed);
    assert_eq!(failed.stderr.as_deref(), Some("why\n"));
    assert!(
        failed.error.as_deref().unwrap().contains("exit status: 3"),
        "{failed:?}"
    );
}
