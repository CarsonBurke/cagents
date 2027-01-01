//! `cagents daemon restart`, which a window also runs on the device it shows
//! when that device's daemon doesn't answer. It asks the daemon nothing it
//! needs an answer to: the process is found and pinned from its own lock.
use super::*;
use cagents::daemon::restart::Review;

/// How long `--check` asks a daemon that is still reconnecting chats and
/// terminals. A window checks another computer this way over SSH and gives
/// that thirty seconds, of which connecting can take fifteen.
const CHECK_PATIENCE: Duration = Duration::from_secs(5);

pub(super) fn execute(check: bool, confirm: Option<String>) -> Result<CommandOutput, AppError> {
    let target = cagents::daemon::restart_target()
        .map_err(|error| AppError::new("daemon_process", error))?;
    if check {
        let review = review(target.as_ref(), CHECK_PATIENCE);
        return Ok(CommandOutput {
            command: "daemon.restart",
            human: describe(&review),
            data: serde_json::to_value(review)
                .map_err(|error| AppError::new("serialization", error))?,
        });
    }
    match confirm {
        Some(named) => {
            if target.as_ref().map(name) != Some(named.as_str()) {
                return Err(AppError::new(
                    "daemon_changed",
                    "The background service this confirmation names isn't the one running now, so nothing was stopped. Check again before restarting.",
                ));
            }
        }
        // One that isn't running has nothing to interrupt.
        None if target.is_none() => {}
        None => {
            if !io::stdin().is_terminal() {
                return Err(AppError::new(
                    "confirmation_required",
                    "interactive confirmation requires a terminal; pass the `daemon` that `cagents --json daemon restart --check` names to --confirm",
                ));
            }
            if !confirmed(&review(target.as_ref(), DAEMON_STOP_TIMEOUT))? {
                return Ok(CommandOutput {
                    command: "daemon.restart",
                    data: json!({ "outcome": "cancelled", "stopped": false }),
                    human: "Restart cancelled; nothing was stopped".into(),
                });
            }
        }
    }
    let stopped = target.is_some();
    if let Some(target) = target {
        target
            .terminate()
            .map_err(|error| AppError::new("daemon_process", error))?;
    }
    start(stopped)?;
    Ok(CommandOutput {
        command: "daemon.restart",
        data: json!({ "outcome": "restarted", "stopped": stopped }),
        human: format!(
            "{} background service {}",
            instance::NAME,
            if stopped { "restarted" } else { "started" }
        ),
    })
}

fn name(target: &cagents::daemon::RestartTarget) -> &str {
    target.proof().host_incarnation.as_str()
}

/// What stopping `target` ends, asked of the daemon itself. One that refuses,
/// or doesn't answer within an ordinary request's wait, leaves the counts
/// unknown. One that refuses only because it is still reconnecting chats and
/// terminals is asked again for up to `patience`.
fn review(target: Option<&cagents::daemon::RestartTarget>, patience: Duration) -> Review {
    let Some(target) = target else {
        return Review::default();
    };
    let counted = daemon_socket_path().ok().and_then(|socket| {
        counted(patience, || {
            let mut client = ControlClient::connect(&socket)?;
            if client.proof() != target.proof() {
                return Ok(None);
            }
            Ok(Some(client.shutdown_preflight()?.capability))
        })
    });
    Review {
        daemon: Some(name(target).to_owned()),
        sessions: counted.as_ref().map(|counted| counted.live_terminals),
        background_subagents: counted.as_ref().map(|counted| counted.background_subagents),
    }
}

/// The count `ask` gets, if any: it answers `None` where another daemon has
/// taken over from the one to restart.
fn counted(
    patience: Duration,
    ask: impl FnMut() -> Result<Option<ShutdownCapability>, ControlError>,
) -> Option<ShutdownCapability> {
    patience::until_taken_up(patience, ask).ok().flatten()
}

fn describe(review: &Review) -> String {
    match (review.daemon.is_some(), review.sessions) {
        (false, _) => "The background service isn't running; a restart only starts it".into(),
        (true, None) => "The background service didn't say what it runs. Restarting it closes every chat and terminal and stops their agents. Agents given a task by another agent, the command line or a phone may go on by themselves afterwards. You can resume a chat afterwards if its agent saved it. Files and drafts are kept".into(),
        (true, Some(sessions)) => format!(
            "Restarting closes {} and stops their agents{}. Agents given a task by another agent, the command line or a phone may go on by themselves afterwards. You can resume a chat afterwards if its agent saved it. Files and drafts are kept",
            cagents::control::chats_and_terminals(sessions),
            match review.background_subagents.unwrap_or_default() {
                0 => String::new(),
                1 => ", with a background subagent at work".into(),
                subagents => format!(", with {subagents} background subagents at work"),
            }
        ),
    }
}

fn confirmed(review: &Review) -> Result<bool, AppError> {
    let input = |error| AppError::new("confirmation_input", error);
    eprint!("{}. Type yes to restart: ", describe(review));
    io::stderr().flush().map_err(input)?;
    let mut answer = String::new();
    io::stdin().read_line(&mut answer).map_err(input)?;
    Ok(answer.trim() == "yes")
}

/// Starts the daemon as `cagents daemon start` does, in a process of its own:
/// while an installation waits to be served, that routes to the build whose
/// daemon this was, which this process can no longer ask.
fn start(stopped: bool) -> Result<(), AppError> {
    let failed = |reason: &dyn std::fmt::Display| {
        AppError::new(
            "daemon_start",
            if stopped {
                format!("The background service stopped, but it didn't start again: {reason}")
            } else {
                format!("The background service didn't start: {reason}")
            },
        )
    };
    let executable = cagents::process::current_executable().map_err(|error| failed(&error))?;
    let mut command = Command::new(executable);
    command
        .args(["--json", "daemon", "start"])
        .env_remove("CAGENTS_NO_START")
        .stdin(Stdio::null());
    cagents::install_guard::sanitize_child_environment(&mut command);
    let output = command.output().map_err(|error| failed(&error))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    Err(failed(&reported(&stderr).unwrap_or_else(|| {
        format!("`cagents daemon start` ended with {}", output.status)
    })))
}

/// The message of the error a `--json` command wrote to `stderr`, which can
/// hold warnings before it.
fn reported(stderr: &str) -> Option<String> {
    stderr.lines().rev().find_map(|line| {
        let error: Value = serde_json::from_str(line).ok()?;
        Some(error.get("error")?.get("message")?.as_str()?.to_owned())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_restart_says_what_it_stops_or_that_it_cannot_know() {
        assert_eq!(
            describe(&Review::default()),
            "The background service isn't running; a restart only starts it"
        );
        let mut review = Review {
            daemon: Some("incarnation".into()),
            ..Review::default()
        };
        assert!(describe(&review).starts_with("The background service didn't say what it runs."));
        review.sessions = Some(4);
        review.background_subagents = Some(2);
        assert_eq!(
            describe(&review),
            "Restarting closes 4 chats and terminals and stops their agents, with 2 background subagents at work. Agents given a task by another agent, the command line or a phone may go on by themselves afterwards. You can resume a chat afterwards if its agent saved it. Files and drafts are kept"
        );
    }

    fn refused(message: &str) -> ControlError {
        ControlError::Remote {
            code: ProtocolErrorCode::TerminalUnavailable,
            message: message.into(),
            retryable: true,
        }
    }

    /// The daemon can't count while it is still reconnecting what an earlier
    /// one left. Any other refusal is its answer.
    #[test]
    fn a_count_waits_for_chats_and_terminals_to_be_reconnected() {
        use cagents::terminal::ipc::{DAEMON_STOPPING, DAEMON_TAKING_OVER};
        let mut asked = 0;
        let found = counted(Duration::from_secs(30), || {
            asked += 1;
            if asked < 3 {
                return Err(refused(DAEMON_TAKING_OVER));
            }
            Ok(Some(capability(4)))
        });
        assert_eq!(found, Some(capability(4)));
        assert_eq!(asked, 3);

        let mut asked = 0;
        let found = counted(Duration::from_secs(30), || {
            asked += 1;
            Err(refused(DAEMON_STOPPING))
        });
        assert_eq!((found, asked), (None, 1));

        let mut asked = 0;
        let found = counted(Duration::from_millis(60), || {
            asked += 1;
            Err(refused(DAEMON_TAKING_OVER))
        });
        assert_eq!(found, None);
        assert!(asked > 1);
    }

    fn capability(live_terminals: u64) -> ShutdownCapability {
        ShutdownCapability {
            proof: HostSessionProof {
                host_session_id: cagents::model::HostSessionId::new("host"),
                boot_id: cagents::model::BootId::new("boot"),
                host_incarnation: cagents::model::HostIncarnation::new("incarnation"),
            },
            token: "token".into(),
            inventory_generation: 1,
            live_terminals,
            background_subagents: 0,
            background_identity: String::new(),
            expires_at_unix_ms: i64::MAX,
        }
    }

    #[test]
    fn a_failed_starts_own_reason_is_repeated() {
        assert_eq!(
            reported("cagents: a warning\n{\"ok\":false,\"error\":{\"kind\":\"daemon_start\",\"message\":\"no space left\"}}\n").as_deref(),
            Some("no space left")
        );
        assert_eq!(reported("killed"), None);
    }

    /// The window reads these fields from a device of another version.
    #[test]
    fn a_review_keeps_the_fields_another_version_reads() {
        assert_eq!(
            serde_json::to_value(Review {
                daemon: Some("incarnation".into()),
                sessions: Some(3),
                background_subagents: None,
            })
            .unwrap(),
            json!({ "daemon": "incarnation", "sessions": 3, "background_subagents": null })
        );
        assert_eq!(
            serde_json::from_value::<Review>(json!({ "daemon": null })).unwrap(),
            Review::default()
        );
    }

    /// A confirmation only ever applies to the daemon it names, so one given
    /// for a daemon that has since gone starts nothing either.
    #[test]
    fn a_confirmation_for_a_daemon_that_is_gone_does_nothing() {
        const CHILD: &str = "CAGENTS_TEST_DAEMON_RESTART_GONE";
        const TEST: &str =
            "control::daemon_restart::tests::a_confirmation_for_a_daemon_that_is_gone_does_nothing";
        if std::env::var_os(CHILD).is_none() {
            let root = tempfile::tempdir().unwrap();
            let runtime = root.path().join("runtime");
            std::fs::create_dir(&runtime).unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env(CHILD, "1")
                .env("XDG_CONFIG_HOME", root.path().join("config"))
                .env("XDG_DATA_HOME", root.path().join("data"))
                .env("XDG_RUNTIME_DIR", &runtime)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        }
        let checked = execute(true, None).map_err(|error| error.message).unwrap();
        assert_eq!(checked.data["daemon"], Value::Null);
        let refused = execute(false, Some("incarnation".into()))
            .err()
            .expect("nothing by that name runs");
        assert_eq!(refused.kind, "daemon_changed");
        assert!(
            cagents::daemon::restart_target().unwrap().is_none(),
            "a refused restart started a daemon"
        );
    }

    #[test]
    fn a_restart_is_checked_or_confirmed_but_not_both() {
        for argv in [
            &["cagents", "daemon", "restart", "--check"][..],
            &["cagents", "daemon", "restart", "--confirm", "incarnation"],
            &["cagents", "daemon", "restart"],
        ] {
            assert!(Cli::try_parse_from(argv).is_ok(), "{argv:?}");
        }
        assert!(
            Cli::try_parse_from(["cagents", "daemon", "restart", "--check", "--confirm", "x"])
                .is_err()
        );
    }
}
