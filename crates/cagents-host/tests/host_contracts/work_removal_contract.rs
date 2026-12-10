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
