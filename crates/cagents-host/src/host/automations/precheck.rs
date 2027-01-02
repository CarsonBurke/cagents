//! A precheck is an explicitly authorized shell command, executed once. Reuse
//! the repository process runner's bounded pipes, deadline and group teardown.

use std::{path::Path, time::Duration};

pub(super) mod worker;

use crate::{
    agent_execution::{AUTHORITY_ENV, MAX_DIAGNOSTIC_BYTES, truncate},
    automations::{FiringState, Precheck, SkipReason},
    process::{CancellationToken, CommandSpec, ProcessExecutor, ProcessFailureKind},
};

#[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum Outcome {
    Passed,
    Stopped {
        state: FiringState,
        skip: Option<SkipReason>,
        diagnostic: String,
    },
}

pub(super) fn run(
    executor: &dyn ProcessExecutor,
    precheck: &Precheck,
    directory: &Path,
    cancellation: &CancellationToken,
) -> Outcome {
    let command = CommandSpec::new("/bin/sh")
        .args(["-c", precheck.command.as_str()])
        .cwd(directory)
        // A daemon-supplied child capability is never inherited by a shell
        // predicate. The eventual accepted agent gets its own real authority.
        .env_remove(AUTHORITY_ENV)
        .timeout(Duration::from_secs(u64::from(precheck.timeout_seconds)))
        // How it exits decides, however much it prints.
        .keep_output_ends();
    match executor.execute(&command, cancellation) {
        Ok(output) if output.success => Outcome::Passed,
        Ok(output) => Outcome::Stopped {
            state: FiringState::Skipped,
            skip: Some(SkipReason::PrecheckExit),
            diagnostic: detail(
                &format!(
                    "Precheck exited with {}",
                    output
                        .exit_code
                        .map_or_else(|| "a signal".into(), |code| format!("status {code}"))
                ),
                &output.stderr,
                &output.stdout,
            ),
        },
        Err(failure) => {
            let message = if failure.kind == ProcessFailureKind::TimedOut {
                timeout_diagnostic(precheck.timeout_seconds)
            } else {
                failure.message.clone()
            };
            Outcome::Stopped {
                state: if failure.kind == ProcessFailureKind::Cancelled {
                    FiringState::Cancelled
                } else {
                    FiringState::Failed
                },
                skip: None,
                diagnostic: detail(&message, &failure.stderr, &failure.stdout),
            }
        }
    }
}

pub(super) fn timeout_diagnostic(timeout_seconds: u32) -> String {
    let unit = if timeout_seconds == 1 {
        "second"
    } else {
        "seconds"
    };
    format!("Its first command was stopped because it took longer than {timeout_seconds} {unit}.")
}

fn detail(message: &str, stderr: &[u8], stdout: &[u8]) -> String {
    let mut text = message.to_owned();
    // Half for each, so that neither hides what the other says.
    let share = MAX_DIAGNOSTIC_BYTES.saturating_sub(message.len()) / 2;
    for bytes in [stderr, stdout] {
        if !bytes.is_empty() {
            text.push('\n');
            text.push_str(end(
                &String::from_utf8_lossy(bytes),
                share.saturating_sub(1),
            ));
        }
    }
    truncate(&mut text, MAX_DIAGNOSTIC_BYTES);
    text
}

/// The end of `output`, where a command says why it failed, in whole lines
/// where it has any.
fn end(output: &str, limit: usize) -> &str {
    if output.len() <= limit {
        return output;
    }
    let mut start = output.len() - limit;
    while !output.is_char_boundary(start) {
        start += 1;
    }
    let kept = &output[start..];
    match kept.split_once('\n') {
        Some((_, lines)) if !lines.is_empty() => lines,
        _ => kept,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::SystemProcessExecutor;

    #[test]
    fn nonzero_precheck_is_a_skip_and_runs_in_exact_target() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("marker"), "fixture").unwrap();
        let result = run(
            &SystemProcessExecutor,
            &Precheck {
                command: "test -f marker || exit 3; printf 'not ready' >&2; exit 7".into(),
                timeout_seconds: 5,
            },
            directory.path(),
            &CancellationToken::default(),
        );
        assert!(
            matches!(result, Outcome::Stopped { state: FiringState::Skipped, skip: Some(SkipReason::PrecheckExit), diagnostic } if diagnostic.contains("status 7") && diagnostic.contains("not ready"))
        );
    }

    #[test]
    fn how_much_a_precheck_prints_does_not_decide() {
        let run = |command: &str| {
            run(
                &SystemProcessExecutor,
                &Precheck {
                    command: format!("yes noise | head -c 1048576 | tee /dev/stderr; {command}"),
                    timeout_seconds: 30,
                },
                Path::new("/"),
                &CancellationToken::default(),
            )
        };
        assert_eq!(run("exit 0"), Outcome::Passed);
        assert!(matches!(
            run("echo not ready >&2; exit 7"),
            Outcome::Stopped { state: FiringState::Skipped, diagnostic, .. }
                if diagnostic.contains("not ready") && diagnostic.len() <= MAX_DIAGNOSTIC_BYTES
        ));
    }

    #[test]
    fn cancellation_is_distinct_from_nonzero_precheck() {
        let cancellation = CancellationToken::default();
        cancellation.cancel();
        assert!(matches!(
            run(
                &SystemProcessExecutor,
                &Precheck {
                    command: "exit 0".into(),
                    timeout_seconds: 5,
                },
                Path::new("/"),
                &cancellation
            ),
            Outcome::Stopped {
                state: FiringState::Cancelled,
                skip: None,
                ..
            }
        ));
    }

    #[test]
    fn timeout_reports_stopped_first_command_clearly() {
        let result = run(
            &SystemProcessExecutor,
            &Precheck {
                command: "sleep 3".into(),
                timeout_seconds: 1,
            },
            Path::new("/"),
            &CancellationToken::default(),
        );
        assert!(matches!(
            result,
            Outcome::Stopped {
                state: FiringState::Failed,
                skip: None,
                diagnostic,
            } if diagnostic == "Its first command was stopped because it took longer than 1 second."
        ));
    }
}
