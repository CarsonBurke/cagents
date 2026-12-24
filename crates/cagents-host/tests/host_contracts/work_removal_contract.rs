use crate::{
    host_fixture::{Options, PrivateHostFixture},
    private_cli_capture::{DEFAULT_CLI_ENVIRONMENT, PrivateEnvironment, capture},
};
use cagents::{
    work::{Keep, RemovalPlan},
    worktree_content::Verdict,
};
use std::{
    os::unix::fs::symlink,
    path::Path,
    time::{Duration, Instant},
};

#[test]
fn work_rm_with_an_empty_linked_checkout() {
    let fixture_environment = PrivateEnvironment {
        adopted_path: true,
        ..DEFAULT_CLI_ENVIRONMENT
    };
    let timeout = Duration::from_secs(90);
    let mut fixture = PrivateHostFixture::new_unstarted(Options {
        daemon_environment: fixture_environment,
        cli_environment: DEFAULT_CLI_ENVIRONMENT,
        readiness_timeout: Duration::from_secs(30),
        command_timeout: timeout,
        close_timeout: Duration::from_secs(20),
    });
    fixture.init_project("main", true);
    let project = fixture.root.path().join("project");
    let checkout = project.join(".worktrees/empty");
    let git = fixture_environment
        .spec(fixture.root.path(), Path::new("/usr/bin/git"))
        .cwd(&project)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    let run_git = |args: &[&str]| {
        let output = capture(
            git.clone().args(args.iter().copied()),
            Instant::now() + timeout,
        )
        .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
        output.stdout
    };
    run_git(&[
        "worktree",
        "add",
        "--quiet",
        "-b",
        "empty",
        ".worktrees/empty",
    ]);

    run_git(&[
        "worktree",
        "add",
        "--quiet",
        "-b",
        "branch-alias",
        ".worktrees/other",
    ]);

    let alias = project.join("checkout-alias");
    symlink(".worktrees/empty", &alias).unwrap();
    symlink(".worktrees/empty", project.join("branch-alias")).unwrap();

    fixture.start_daemon();
    let project_arg = project.to_str().unwrap();
    fixture.cli(&["project", "open", project_arg]);
    let preview = fixture.cli(&["work", "rm", "empty", "--project", project_arg, "--dry-run"]);
    let plan: RemovalPlan = serde_json::from_value(preview["plan"].clone()).unwrap();
    assert_eq!(plan.inspection.path, checkout);
    assert_eq!(plan.inspection.verdict, Verdict::Landed);
    let token = plan.inspection.token.as_deref().expect("preview token");
    assert!(!token.is_empty());
    assert!(plan.permits(Keep::Nothing, false).is_ok());
    assert!(preview["removed"].is_null());
    assert!(checkout.join(".git").is_file());

    for name in [
        alias.to_str().unwrap(),
        "checkout-alias",
        ".worktrees/../.worktrees/empty",
    ] {
        let preview = fixture.cli(&["work", "rm", name, "--project", project_arg, "--dry-run"]);
        let alias_plan: RemovalPlan = serde_json::from_value(preview["plan"].clone()).unwrap();
        assert_eq!(alias_plan.inspection.path, checkout, "{name}");
        assert_eq!(
            alias_plan.inspection.token.as_deref(),
            Some(token),
            "{name}"
        );
        assert!(preview["removed"].is_null());
        assert!(checkout.join(".git").is_file());
    }

    let ambiguous = fixture.output(&[
        "work",
        "rm",
        "branch-alias",
        "--project",
        project_arg,
        "--dry-run",
    ]);
    assert!(!ambiguous.status.success(), "{ambiguous:?}");
    let response: serde_json::Value = serde_json::from_slice(&ambiguous.stderr).unwrap();
    let error = response["error"]["message"].as_str().unwrap();
    assert!(error.contains("2 cards are named branch-alias"), "{error}");

    // Confirmed removal requires the live worktree process census on Linux.
    #[cfg(target_os = "linux")]
    {
        let result = fixture.cli(&[
            "work",
            "rm",
            "empty",
            "--project",
            project_arg,
            "--yes",
            "--token",
            token,
        ]);
        assert_eq!(result["removed"]["path"], checkout.to_str().unwrap());
        assert!(!checkout.try_exists().unwrap());

        let branch_head = run_git(&["rev-parse", "--verify", "refs/heads/empty"]);
        let branch_head = std::str::from_utf8(&branch_head).unwrap().trim_end();
        assert_eq!(plan.inspection.head.as_deref(), Some(branch_head));
    }
}

/// A pin puts any card in the Landed column, so the column alone must never
/// be why a worktree goes.
#[cfg(target_os = "linux")]
#[test]
fn work_rm_landed_removes_only_what_loses_nothing() {
    let fixture_environment = PrivateEnvironment {
        adopted_path: true,
        ..DEFAULT_CLI_ENVIRONMENT
    };
    let timeout = Duration::from_secs(90);
    let mut fixture = PrivateHostFixture::new_unstarted(Options {
        daemon_environment: fixture_environment,
        cli_environment: DEFAULT_CLI_ENVIRONMENT,
        readiness_timeout: Duration::from_secs(30),
        command_timeout: timeout,
        close_timeout: Duration::from_secs(20),
    });
    fixture.init_project("main", true);
    let project = fixture.root.path().join("project");
    let git = fixture_environment
        .spec(fixture.root.path(), Path::new("/usr/bin/git"))
        .cwd(&project)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    let git_answers = |args: &[&str]| {
        let command = git.clone().args(args.iter().copied());
        let output = capture(command, Instant::now() + timeout).unwrap();
        output.status.success()
    };
    let run_git = |args: &[&str]| assert!(git_answers(args), "git {args:?}");
    let branches = [
        "done", "built", "busy", "unsaved", "secret", "ahead", "recent", "unpinned",
    ];
    let checkout = |branch: &str| project.join(".worktrees").join(branch);
    for branch in branches {
        let path = format!(".worktrees/{branch}");
        run_git(&["worktree", "add", "--quiet", "-b", branch, &path]);
    }
    let detached = checkout("detached");
    let detached_arg = detached.to_str().unwrap();
    run_git(&["worktree", "add", "--quiet", "--detach", detached_arg]);
    // The fixture's repository is made without Git's templates.
    let info = project.join(".git/info");
    std::fs::create_dir_all(&info).unwrap();
    std::fs::write(info.join("exclude"), ".worktrees\n.env\ntarget\n*.pyc\n").unwrap();
    std::fs::create_dir(checkout("built").join("target")).unwrap();
    std::fs::write(checkout("built").join("target/output"), "built").unwrap();
    // A virtual environment ignores itself, and Git then lists what is in it
    // as well. Bytecode is often ignored only by its extension.
    for (file, content) in [
        (".venv/.gitignore", "*\n"),
        (".venv/bin/python", "made"),
        ("tools/__pycache__/a.pyc", "made"),
    ] {
        let file = checkout("built").join(file);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, content).unwrap();
    }
    std::fs::write(checkout("unsaved").join("draft"), "only copy").unwrap();
    std::fs::write(checkout("secret").join(".env"), "KEY=1").unwrap();
    let commit = |directory: &Path, date: Option<&str>| {
        run_git(&["-C", directory.to_str().unwrap(), "add", "--all"]);
        let mut command = git
            .clone()
            .cwd(directory)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid");
        if let Some(date) = date {
            command = command.env("GIT_COMMITTER_DATE", date);
        }
        let command = command.args(["commit", "--quiet", "-m", "work"]);
        let output = capture(command, Instant::now() + timeout).unwrap();
        assert!(output.status.success(), "{output:?}");
    };
    std::fs::write(checkout("ahead").join("work"), "committed only here").unwrap();
    // Old, so that only where its commit is keeps it.
    commit(&checkout("ahead"), Some("2020-01-01T00:00:00Z"));
    // Landed as a squash merge would, moments ago.
    std::fs::write(checkout("recent").join("landed"), "landed").unwrap();
    commit(&checkout("recent"), None);
    std::fs::write(project.join("landed"), "landed").unwrap();
    // Dated apart, or both would be one commit and the branch have none.
    commit(&project, Some("2020-01-01T00:00:00Z"));
    let mut residents = [checkout("busy"), detached.clone()].map(|directory| {
        std::process::Command::new("sleep")
            .arg("600")
            .current_dir(directory)
            .spawn()
            .unwrap()
    });

    fixture.start_daemon();
    let project_arg = project.to_str().unwrap();
    fixture.cli(&["project", "open", project_arg]);
    for item in branches[..7].iter().copied().chain([detached_arg]) {
        fixture.cli(&["work", "pin", item, "landed", "--project", project_arg]);
    }
    let names = |entries: &serde_json::Value| {
        let mut names = entries
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["item"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        names.sort();
        names
    };
    let landed = |flag| ["work", "rm", "--landed", "--project", project_arg, flag];

    let preview = fixture.cli(&landed("--dry-run"));
    assert_eq!(names(&preview["plans"]), ["built", "done"], "{preview}");
    assert_eq!(
        names(&preview["kept"]),
        [detached_arg, "ahead", "busy", "recent", "secret", "unsaved"],
        "{preview}"
    );
    let reason = |item: &str| {
        let kept = preview["kept"].as_array().unwrap();
        let entry = kept.iter().find(|entry| entry["item"] == item).unwrap();
        entry["reason"].as_str().unwrap().to_owned()
    };
    assert!(reason("busy").contains("is using this worktree"));
    assert!(reason("recent").contains("worked in"));
    assert!(reason("secret").contains(".env"));
    assert!(!reason("ahead").contains("worked in"), "{preview}");
    assert!(preview["removed"].is_null());
    let unconfirmed = fixture.output(&landed("--dry-run")[..5]);
    assert!(!unconfirmed.status.success(), "{unconfirmed:?}");
    let refused: serde_json::Value = serde_json::from_slice(&unconfirmed.stderr).unwrap();
    assert_eq!(refused["error"]["kind"], "work_removal_unconfirmed");
    for branch in branches {
        assert!(checkout(branch).join(".git").is_file(), "{branch}");
    }

    let result = fixture.cli(&landed("--yes"));
    assert_eq!(result["removed"].as_array().unwrap().len(), 2, "{result}");
    for branch in ["done", "built"] {
        assert!(!checkout(branch).try_exists().unwrap(), "{branch}");
        // Its branch stays.
        run_git(&["rev-parse", "--verify", "--quiet", branch]);
    }
    assert!(checkout("busy").exists() && detached.exists());

    // Once nothing uses them, they go too, and a branch only where there is
    // one and it was asked for.
    for resident in &mut residents {
        resident.kill().unwrap();
        resident.wait().unwrap();
    }
    let result = fixture.cli(&[&landed("--yes")[..], &["--delete-branch"]].concat());
    let removed = result["removed"].as_array().unwrap();
    assert_eq!(removed.len(), 2, "{result}");
    assert!(
        removed.iter().all(|entry| entry["branch_error"].is_null()),
        "{result}"
    );
    assert!(!checkout("busy").exists() && !detached.exists());
    assert!(!git_answers(&[
        "rev-parse",
        "--verify",
        "--quiet",
        "refs/heads/busy"
    ]));
    assert_eq!(
        std::fs::read(checkout("unsaved").join("draft")).unwrap(),
        b"only copy"
    );
    assert_eq!(
        std::fs::read(checkout("secret").join(".env")).unwrap(),
        b"KEY=1"
    );
    for branch in ["ahead", "recent", "unpinned"] {
        assert!(checkout(branch).join(".git").is_file(), "{branch}");
    }
}
