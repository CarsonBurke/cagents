//! Bounded private CLI capture, including responses larger than a pipe buffer.
use cagents::process::{
    CancellationToken, CommandSpec, ProcessExecutor, ProcessFailure, ProcessFailureKind,
    SystemProcessExecutor,
};
use std::{
    ffi::{OsStr, OsString},
    os::unix::process::ExitStatusExt,
    path::Path,
    process::{Command, ExitStatus, Output, Stdio},
    time::Instant,
};

const STREAM_LIMIT: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy)]
pub(super) struct PrivateEnvironment {
    pub inherit_authority: bool,
    pub claude_config: bool,
    pub terminal: bool,
    pub adopted_path: bool,
}

pub(super) const DEFAULT_CLI_ENVIRONMENT: PrivateEnvironment = PrivateEnvironment {
    inherit_authority: true,
    claude_config: true,
    terminal: false,
    adopted_path: false,
};

impl PrivateEnvironment {
    fn variables(self, root: &Path) -> Vec<(&'static str, OsString)> {
        let mut vars: Vec<_> = [
            ("HOME", "home"),
            ("XDG_RUNTIME_DIR", "run"),
            ("XDG_DATA_HOME", "data"),
            ("XDG_CONFIG_HOME", "config"),
            ("XDG_CACHE_HOME", "cache"),
            ("TMPDIR", "tmp"),
        ]
        .map(|(name, leaf)| (name, root.join(leaf).into_os_string()))
        .into();
        vars.push((
            "PATH",
            format!("{}:/usr/bin:/bin", root.join("bin").display()).into(),
        ));
        if self.claude_config {
            vars.push((
                "CLAUDE_CONFIG_DIR",
                root.join("home/.claude").into_os_string(),
            ));
        }
        if self.terminal {
            vars.push(("TERM", "xterm-256color".into()));
        }
        // A fixture that kills its daemon looks at what is left.
        vars.push((cagents::daemon::supervision::SUPERVISOR_ENV, "off".into()));
        if self.adopted_path {
            vars.push((cagents::account::probe::login_path::ADOPTED_ENV, "1".into()));
        }
        vars
    }

    pub fn command(self, root: &Path, program: impl AsRef<OsStr>) -> Command {
        let mut command = Command::new(program);
        command
            .env_clear()
            .envs(self.variables(root))
            .current_dir(root)
            .stdin(Stdio::null());
        let name = cagents::agent_execution::AUTHORITY_ENV;
        if self.inherit_authority
            && let Some(authority) = std::env::var_os(name)
        {
            command.env(name, authority);
        }
        command
    }

    pub fn spec(self, root: &Path, program: &Path) -> CommandSpec {
        let mut spec = CommandSpec::new(program).cwd(root);
        for (name, _) in std::env::vars_os() {
            if !self.inherit_authority || name != cagents::agent_execution::AUTHORITY_ENV {
                spec = spec.env_remove(name);
            }
        }
        for (name, value) in self.variables(root) {
            spec = spec.env(name, value);
        }
        spec
    }
}

pub fn private_cli(root: &Path) -> CommandSpec {
    DEFAULT_CLI_ENVIRONMENT
        .spec(root, super::cli::cagents())
        .arg("--json")
}

pub fn capture(spec: CommandSpec, deadline: Instant) -> Result<Output, ProcessFailure> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(ProcessFailure {
            kind: ProcessFailureKind::TimedOut,
            program: spec.program,
            exit_code: None,
            signal: None,
            stdout: Vec::new(),
            stderr: Vec::new(),
            message: "private CLI deadline expired before spawn".into(),
            started: false,
        });
    }
    // Preserve the caller's remaining budget across readiness retries. The
    // executor starts that duration after spawn and allows its existing bounded
    // termination/reap grace, so this is not a hard wall-clock return deadline.
    // Both streams drain while waiting, including timeout/output-limit teardown.
    let output = SystemProcessExecutor.execute(
        &spec
            .timeout(remaining)
            .output_limits(STREAM_LIMIT, STREAM_LIMIT),
        &CancellationToken::new(),
    )?;
    let status = match (output.exit_code, output.signal) {
        (Some(code), None) => ExitStatus::from_raw(code << 8),
        (None, Some(signal)) => ExitStatus::from_raw(signal),
        _ => unreachable!("executor returned without an exit code or signal"),
    };
    Ok(Output {
        status,
        stdout: output.stdout,
        stderr: output.stderr,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn private_program(root: &Path, program: &str) -> CommandSpec {
        let mut spec = private_cli(root);
        spec.program = program.into();
        spec.arguments.clear();
        spec
    }

    #[test]
    fn captures_both_large_streams_and_preserves_nonzero_exit() {
        const BYTES: usize = 1024 * 1024 + 65536;
        let root = tempfile::tempdir().unwrap();
        let spec = private_program(root.path(), "/bin/sh").args([
            "-c",
            "head -c 1114112 /dev/zero; head -c 1114112 /dev/zero >&2; exit 7",
        ]);
        let output = capture(spec, Instant::now() + Duration::from_secs(10)).unwrap();
        assert_eq!(output.status.code(), Some(7));
        assert_eq!(output.stdout, vec![0; BYTES]);
        assert_eq!(output.stderr, vec![0; BYTES]);
    }

    /// The Codex qualification's environment: a terminal and the adopted
    /// `PATH`, without the caller's authority or Claude configuration.
    #[test]
    fn a_terminal_environment_drains_output_larger_than_a_pipe() {
        let root = tempfile::tempdir().unwrap();
        let environment = PrivateEnvironment {
            inherit_authority: false,
            claude_config: false,
            terminal: true,
            adopted_path: true,
        };
        let spec = environment.spec(root.path(), Path::new("/bin/sh")).args([
            "-c",
            "head -c 1048576 /dev/zero; head -c 1048576 /dev/zero >&2",
        ]);
        let started = Instant::now();
        let output = capture(spec, started + Duration::from_secs(20)).unwrap();
        let elapsed = started.elapsed();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout.len(), 1048576);
        assert_eq!(output.stderr.len(), 1048576);
        assert!(
            elapsed < Duration::from_secs(10),
            "capture took {elapsed:?}"
        );
    }

    #[test]
    fn preserves_signal_exit_status() {
        let root = tempfile::tempdir().unwrap();
        let spec = private_program(root.path(), "/bin/sh").args(["-c", "kill -TERM $$"]);
        let output = capture(spec, Instant::now() + Duration::from_secs(5)).unwrap();
        assert!(!output.status.success());
        assert_eq!(output.status.code(), None);
        assert_eq!(output.status.signal(), Some(15));
    }

    #[test]
    fn private_profile_and_directory_survive_capture() {
        let root = tempfile::tempdir().unwrap();
        let spec = private_program(root.path(), "/bin/sh").args([
            "-c",
            "printf '%s\\n' \"$HOME\" \"$CLAUDE_CONFIG_DIR\" \"$TMPDIR\" \"${CAGENTS_AGENT_AUTHORITY+present}\"",
        ]);
        let command = spec.to_command();
        let environment: std::collections::BTreeMap<_, _> = command.get_envs().collect();
        assert_eq!(
            environment.values().filter(|value| value.is_some()).count(),
            9
        );
        assert!(std::env::vars_os().all(|(name, _)| {
            name == cagents::agent_execution::AUTHORITY_ENV
                || environment.contains_key(name.as_os_str())
        }));
        let output = capture(spec, Instant::now() + Duration::from_secs(5)).unwrap();
        assert!(output.status.success());
        let variables = String::from_utf8(output.stdout).unwrap();
        let mut values = variables.lines();
        assert_eq!(values.next(), root.path().join("home").to_str());
        assert_eq!(values.next(), root.path().join("home/.claude").to_str());
        assert_eq!(values.next(), root.path().join("tmp").to_str());
        let authority = std::env::var_os(cagents::agent_execution::AUTHORITY_ENV);
        assert_eq!(
            values.next(),
            Some(if authority.is_some() { "present" } else { "" })
        );

        let spec = private_program(root.path(), "/bin/pwd");
        let output = capture(spec, Instant::now() + Duration::from_secs(5)).unwrap();
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8(output.stdout).unwrap().trim(),
            root.path().canonicalize().unwrap().to_str().unwrap()
        );
    }

    #[test]
    fn expired_deadline_does_not_spawn_and_overflow_is_bounded() {
        let failure = capture(CommandSpec::new("/must-not-spawn"), Instant::now()).unwrap_err();
        assert_eq!(failure.kind, ProcessFailureKind::TimedOut);
        assert!(!failure.started);

        let root = tempfile::tempdir().unwrap();
        let spec = private_program(root.path(), "/bin/sh")
            .args(["-c", "head -c 4194305 /dev/zero; exec sleep 300"]);
        let failure = capture(spec, Instant::now() + Duration::from_secs(10)).unwrap_err();
        assert_eq!(failure.kind, ProcessFailureKind::OutputLimit);
        assert!(failure.started);
        assert!(failure.stdout.len() <= 64 * 1024);
        assert!(failure.stderr.len() <= 64 * 1024);
    }

    #[test]
    fn live_child_timeout_preserves_diagnostics() {
        let root = tempfile::tempdir().unwrap();
        let marker = root.path().join("ready");
        let spec = private_program(root.path(), "/bin/sh")
            .args([
                "-c",
                "printf ready; printf diagnostic >&2; printf ready > \"$READY\"; exec sleep 300",
            ])
            .env("READY", &marker);
        let failure = capture(spec, Instant::now() + Duration::from_secs(2)).unwrap_err();
        assert_eq!(failure.kind, ProcessFailureKind::TimedOut);
        assert!(failure.started);
        assert!(marker.exists(), "fixture never reached the stalled command");
        assert_eq!(failure.stdout, b"ready");
        assert_eq!(failure.stderr, b"diagnostic");
    }
}
