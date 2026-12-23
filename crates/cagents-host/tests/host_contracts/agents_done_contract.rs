//! A chat that started agents is told once when they end, whether the daemon
//! ran then or not, and not at all after the person stopped it, until they
//! write to it again. `tests/fixtures/agents-done.py` plays that with this
//! build's executables and reads the daemon's own records.
#![cfg(target_os = "linux")]

use crate::cli;
use std::process::Command;

#[test]
fn a_chat_is_told_once_when_its_agents_end() {
    let script = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/agents-done.py"
    );
    // A message takes up to seven seconds once the last agent has ended, so
    // one that comes twice shows within these twelve.
    let output = Command::new("/usr/bin/python3")
        .args(["-I", "-B", script, "run", "--quiet", "12"])
        .args(["--scene", "down", "--scene", "stop", "--binaries"])
        .arg(cli::cagents().parent().unwrap())
        .env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
