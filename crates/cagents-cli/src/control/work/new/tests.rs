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
    let error = ended(WorktreeOperationState::OutcomeUnknown);
    assert_eq!(error.kind, "work_new_unconfirmed");
    assert!(error.message.contains("work list"), "{}", error.message);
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
