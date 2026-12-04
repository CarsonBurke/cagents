use crate::{
    host_fixture::{Options, PrivateHostFixture},
    private_cli_capture::{DEFAULT_CLI_ENVIRONMENT, PrivateEnvironment, capture},
};
use cagents::{
    work::{Keep, RemovalPlan},
    worktree_content::Verdict,
};
use std::{
    path::Path,
    time::{Duration, Instant},
};

#[test]
fn work_rm_previews_an_empty_linked_checkout() {
    let fixture_environment = PrivateEnvironment {
        adopted_path: true,
        ..DEFAULT_CLI_ENVIRONMENT
    };
    let mut fixture = PrivateHostFixture::new_unstarted(Options {
        daemon_environment: fixture_environment,
        cli_environment: DEFAULT_CLI_ENVIRONMENT,
        readiness_timeout: Duration::from_secs(10),
        command_timeout: Duration::from_secs(20),
        close_timeout: Duration::from_secs(20),
    });
    fixture.init_project("main", true);
    let project = fixture.root.path().join("project");
    let checkout = project.join(".worktrees/empty");
    let create_checkout = fixture_environment
        .spec(fixture.root.path(), Path::new("/usr/bin/git"))
        .cwd(&project)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args([
            "worktree",
            "add",
            "--quiet",
            "-b",
            "empty",
            ".worktrees/empty",
        ]);
    let created = capture(create_checkout, Instant::now() + Duration::from_secs(20)).unwrap();
    assert!(created.status.success(), "{created:?}");

    fixture.start_daemon();
    fixture.cli(&["project", "open", project.to_str().unwrap()]);
    let preview = fixture.cli(&[
        "work",
        "rm",
        "empty",
        "--project",
        project.to_str().unwrap(),
        "--dry-run",
    ]);
    let plan: RemovalPlan = serde_json::from_value(preview["plan"].clone()).unwrap();
    assert_eq!(plan.inspection.path, checkout);
    assert_eq!(plan.inspection.verdict, Verdict::Landed);
    assert!(
        plan.inspection
            .token
            .as_deref()
            .is_some_and(|token| !token.is_empty())
    );
    assert!(plan.permits(Keep::Nothing, false).is_ok());
    assert!(preview["removed"].is_null());
    assert!(checkout.join(".git").is_file());
}
