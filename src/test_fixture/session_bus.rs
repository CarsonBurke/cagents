//! Run an exact test case again on its own D-Bus session bus, where a fake
//! portal or desktop service can own its well-known name without touching the
//! developer's session.
use crate::process::{CancellationToken, CommandSpec, ProcessExecutor, SystemProcessExecutor};
use std::{fs, os::unix::fs::DirBuilderExt, time::Duration};

const CASE: &str = "CAGENTS_TEST_SESSION_BUS_CASE";

// The default session configuration binds under /tmp. A relative socket in
// the child's private working directory also fits under a long TMPDIR.
const CONFIG: &str = r#"<busconfig>
  <type>session</type>
  <listen>unix:path=bus</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*"/>
    <allow receive_sender="*"/>
    <allow own="*"/>
  </policy>
</busconfig>"#;

/// Returns `false` in a child running on a private session bus, where the
/// caller runs the case's body, and `true` in the caller's own process once
/// that child passed. The child inherits none of this process's environment
/// besides `env`: it gets private home and XDG directories, and
/// `dbus-run-session` names the bus.
///
/// `qualified` starts with the calling crate's name, as `module_path!()` does;
/// libtest names a case without it.
pub fn private_session_bus_case(qualified: &str, env: &[(&str, &str)]) -> bool {
    let case = qualified
        .split_once("::")
        .map_or(qualified, |(_crate, case)| case);
    if std::env::var(CASE).as_deref() == Ok(case) {
        return false;
    }
    let root = super::tempdir_with_prefix("cagents-bus-").unwrap();
    fs::write(root.path().join("bus.conf"), CONFIG).unwrap();
    let mut command = CommandSpec::new("/usr/bin/dbus-run-session")
        .cwd(root.path())
        .args(["--config-file=bus.conf", "--"])
        .arg(std::env::current_exe().unwrap())
        .args([
            case,
            "--exact",
            "--nocapture",
            "--test-threads=1",
            "--color=never",
        ]);
    for (name, _) in std::env::vars_os() {
        command = command.env_remove(name);
    }
    for (name, directory) in [
        ("HOME", "home"),
        ("XDG_RUNTIME_DIR", "run"),
        ("XDG_DATA_HOME", "data"),
        ("XDG_CONFIG_HOME", "config"),
        ("XDG_CACHE_HOME", "cache"),
    ] {
        let path = root.path().join(directory);
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        command = command.env(name, path);
    }
    command = command.env("PATH", "/usr/bin:/bin").env(CASE, case);
    for (name, value) in env {
        command = command.env(name, value);
    }
    let command = command
        .timeout(Duration::from_secs(30))
        .output_limits(1024 * 1024, 1024 * 1024);
    let (success, stdout, stderr) =
        match SystemProcessExecutor.execute(&command, &CancellationToken::new()) {
            Ok(output) => (output.success, output.stdout, output.stderr),
            Err(failure) => (false, failure.stdout, failure.stderr),
        };
    let stdout = String::from_utf8_lossy(&stdout);
    let stderr = String::from_utf8_lossy(&stderr);
    // libtest exits successfully even when an exact selector finds no tests.
    assert!(
        success
            && stdout.contains(&format!("test {case} ... ok"))
            && stdout
                .lines()
                .any(|line| line.starts_with("test result: ok. 1 passed; 0 failed;")),
        "{case} failed on a private session bus:\n{stdout}\n{stderr}"
    );
    true
}
