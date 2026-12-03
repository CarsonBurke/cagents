//! The console capacity contract, driven by a synthetic user in a private host.
#[path = "../../tests/support/cli.rs"]
mod cli;
#[path = "../../tests/support/console_fixture.rs"]
mod console_fixture;
#[path = "../../tests/support/host_fixture.rs"]
#[allow(dead_code)] // The integration targets also use standalone daemon and restart methods.
mod host_fixture;
#[path = "../../tests/support/hosted_agent_cleanup.rs"]
mod hosted_agent_cleanup;
#[path = "../../tests/support/private_cli_capture.rs"]
mod private_cli_capture;

use super::fixture_test::{self, MATCHED_HELPER};
use cagents::chat::NativeContinuity;
use host_fixture::PrivateHostFixture;
use serde_json::Value;
use std::{
    fs,
    process::Output,
    thread,
    time::{Duration, Instant},
};

const DAEMON_OWNER: &str = "CAGENTS_TEST_CONSOLE_DAEMON_OWNER";

fn start_console() -> PrivateHostFixture {
    let mut fixture = PrivateHostFixture::with_programs_unstarted(|root| {
        PrivateHostFixture::install_program(
            root,
            "claude",
            include_str!("../../../../tests/fixtures/automation-claude.sh"),
        );
    });
    let mut command = console_fixture::DAEMON_ENVIRONMENT
        .command(fixture.root.path(), std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            thread::current().name().unwrap(),
            "--nocapture",
            "--test-threads=1",
        ])
        .env(MATCHED_HELPER, cli::cagentsd())
        .env("CAGENTS_RETAINED_ACTOR_FIXTURE", "1")
        .env(DAEMON_OWNER, std::process::id().to_string());
    fixture.start_command(command).unwrap();
    fixture
}

fn assert_unregistered_authority_is_refused(fixture: &PrivateHostFixture) {
    let path = fixture.root.path().join("project");
    let command = fixture
        .cli_spec(&["--no-start", "project", "open", path.to_str().unwrap()])
        .env(
            cagents::agent_execution::AUTHORITY_ENV,
            "unregistered-console-fixture",
        );
    let output =
        private_cli_capture::capture(command, Instant::now() + Duration::from_secs(10)).unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let refusal: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(
        refusal["error"]["details"]["code"], "permission_denied",
        "{refusal}"
    );
}

impl PrivateHostFixture {
    /// Runs an `agent spawn` that names an idempotency key, repeating it with
    /// that key while the daemon's acceptance goes unanswered, as the CLI's
    /// error instructs. Acceptance commits durably before the daemon answers,
    /// and a stalled disk can hold that commit past even the CLI's 30 s
    /// acceptance budget, which this capacity contract does not test. The key
    /// keeps a repeat from starting the work twice. Says whether it repeated.
    fn answered_spawn(&self, arguments: &[&str]) -> (Output, bool) {
        let hang_guard = Instant::now() + Duration::from_secs(120);
        let mut repeated = false;
        loop {
            // Thirty seconds per submit, its built-in retry and the 10 s wait
            // can together outlast output()'s whole 20 s, so allow more here.
            let deadline = hang_guard.min(Instant::now() + Duration::from_secs(80));
            let output = self.output_until(arguments, deadline);
            let unanswered = !output.status.success()
                && serde_json::from_slice::<Value>(&output.stderr).is_ok_and(|error| {
                    error["error"]["details"]["idempotency_key"].is_string()
                        && error["error"]["message"]
                            .as_str()
                            .is_some_and(|message| message.contains("the daemon did not answer"))
                });
            if !unanswered {
                return (output, repeated);
            }
            assert!(
                Instant::now() < hang_guard,
                "acceptance never answered: {output:?}"
            );
            repeated = true;
        }
    }

    /// Returns an `agent spawn --wait` receipt with its run, once settled, as
    /// `settled`. The CLI's wait budget is not the contract under test: under
    /// load a run can still be starting when it lapses, so this keeps waiting
    /// on that exact run.
    fn settled_spawn(&self, spawned: Output) -> Value {
        let json = |output: &Output| {
            // Exit 3 is the CLI's timed-out wait; anything else is a failure.
            assert!(matches!(output.status.code(), Some(0 | 3)), "{output:?}");
            let value: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(value["ok"], true, "{value}");
            value["data"].clone()
        };
        let mut receipt = json(&spawned);
        let run = receipt["run"]["id"].as_str().unwrap().to_owned();
        let mut settled = receipt.clone();
        let mut timed_out = !spawned.status.success();
        let hang_guard = Instant::now() + Duration::from_secs(120);
        while timed_out {
            assert!(Instant::now() < hang_guard, "run never settled: {settled}");
            let deadline = hang_guard.min(Instant::now() + Duration::from_secs(20));
            let waited = self.output_until(
                &["--no-start", "agent", "wait", &run, "--timeout", "10"],
                deadline,
            );
            settled = json(&waited)["results"][0].clone();
            timed_out = !waited.status.success();
        }
        receipt["settled"] = settled;
        receipt
    }
}

#[test]
fn user_cli_keeps_100_completed_chats_open_and_replays_without_another_prompt() {
    if let Ok(owner) = std::env::var(DAEMON_OWNER) {
        super::run(fixture_test::synthetic_user_admission(
            owner.parse().unwrap(),
            cli::cagents(),
        ))
        .unwrap();
        return;
    }
    if cagents::retained_fixture::run_isolated_with_worker_environment([
        (MATCHED_HELPER, cli::cagentsd().as_os_str().to_owned()),
        ("TMPDIR", std::env::temp_dir().into_os_string()),
    ]) {
        return;
    }

    let fixture = start_console();
    assert_unregistered_authority_is_refused(&fixture);
    let project_path = fixture.root.path().join("project");
    let project = project_path.to_str().unwrap();
    fixture.cli(&["--no-start", "project", "open", project]);
    let mut completed = std::collections::BTreeMap::new();
    let mut first = None;
    for index in 0..100 {
        let name = format!("capacity-{index}");
        let (spawned, repeated) = fixture.answered_spawn(&[
            "--no-start",
            "agent",
            "spawn",
            "--provider",
            "claude",
            "--repository",
            project,
            "--directory",
            project,
            "--surface",
            "chat",
            "--name",
            &name,
            "--prompt",
            "capacity fixture",
            "--idempotency-key",
            &name,
            "--wait",
            "--timeout",
            "10",
        ]);
        let receipt = fixture.settled_spawn(spawned);
        assert!(receipt["retried"].is_boolean(), "{receipt}");
        // A repeat, or the CLI's own retry after a lost answer, finds the
        // acceptance its unanswered attempt committed.
        assert!(
            receipt["created"] == true || receipt["retried"] == true || repeated,
            "conversation {index}: {receipt}"
        );
        let accepted = &receipt["settled"];
        assert_eq!(accepted["agent"]["origin"], "User");
        assert_eq!(accepted["agent"]["closed"], false);
        assert!(accepted["agent"]["session"]["Chat"].is_object());
        assert_eq!(accepted["run"]["state"], "Succeeded");
        assert_eq!(accepted["run"]["result"]["text"], "SCHEDULED_RESULT");
        let agent = accepted["agent"]["id"].as_str().unwrap().to_owned();
        let run = accepted["run"]["id"].as_str().unwrap().to_owned();
        assert!(completed.insert(agent, run).is_none());
        if index == 0 {
            first = Some(accepted.clone());
        }
    }
    assert_eq!(completed.len(), 100);
    // `agent list` currently has no cursor and reads at most 1024 summaries.
    // Query every exact ID through its documented bounded status command:
    // this avoids aggregating 100 verbose JSON rows in the fixture's stdout pipe.
    // All 100 remain open; neither this loop nor setup closes an agent.
    for (agent, run) in &completed {
        let retained = fixture.cli(&["--no-start", "agent", "status", agent]);
        assert_eq!(retained["agent"]["id"].as_str(), Some(agent.as_str()));
        assert_eq!(retained["run"]["id"].as_str(), Some(run.as_str()));
        assert_eq!(retained["agent"]["origin"], "User");
        assert_eq!(retained["agent"]["closed"], false);
        assert_eq!(retained["run"]["state"], "Succeeded");
        let continuity = &retained["agent"]["session"]["Chat"]["native_continuity"];
        assert!(
            matches!(
                serde_json::from_value(continuity.clone()),
                Ok(NativeContinuity::RetainedClaudeActor { .. })
            ),
            "conversation {agent}: {continuity}"
        );
    }
    let retried = fixture.cli(&[
        "--no-start",
        "agent",
        "spawn",
        "--provider",
        "claude",
        "--repository",
        project,
        "--directory",
        project,
        "--surface",
        "chat",
        "--name",
        "capacity-0",
        "--prompt",
        "capacity fixture",
        "--idempotency-key",
        "capacity-0",
        "--wait",
        "--timeout",
        "10",
    ]);
    let first = first.unwrap();
    assert_eq!(retried["created"], false);
    assert_eq!(retried["agent"]["id"], first["agent"]["id"]);
    assert_eq!(retried["run"]["id"], first["run"]["id"]);
    assert_eq!(retried["run"]["state"], "Succeeded");
    assert_eq!(retried["agent"]["closed"], false);
    let prompts = fs::read_to_string(fixture.root.path().join("prompts")).unwrap();
    assert_eq!(prompts.lines().count(), 100);
    assert!(prompts.lines().all(|line| line == "prompt"));
    // Existing fixture Drop retires the private counted inventory only after
    // all retained-conversation and exactly-once provider assertions above.
}
