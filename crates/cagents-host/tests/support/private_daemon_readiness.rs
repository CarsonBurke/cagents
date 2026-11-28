use crate::private_cli_capture::{capture, private_cli};
use serde_json::Value;
use std::{
    fs,
    path::Path,
    process::Child,
    thread,
    time::{Duration, Instant},
};

fn ready_status(response: &Value) -> bool {
    response["data"]["running"] == true
        && response["data"]["daemon_version"]
            .as_str()
            .is_some_and(|version| !version.is_empty())
}

pub fn wait_for_daemon(root: &Path, daemon: &mut Child) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(10);
    poll_daemon(root, daemon, deadline).map_err(|failure| {
        let log = fs::read_to_string(root.join("daemon.log"))
            .unwrap_or_else(|error| format!("could not read daemon.log: {error}"));
        format!("{failure}\n{log}")
    })
}

fn poll_daemon(root: &Path, daemon: &mut Child, deadline: Instant) -> Result<(), String> {
    let probe = private_cli(root).args(["--no-start", "daemon", "status"]);
    loop {
        ensure_daemon_alive(daemon)?;
        if Instant::now() >= deadline {
            return Err("fixture daemon did not become ready within 10 seconds".into());
        }
        let output = capture(probe.clone(), deadline);
        ensure_daemon_alive(daemon)?;
        let output =
            output.map_err(|failure| format!("daemon status probe failed: {failure:?}"))?;
        if output.status.success()
            && serde_json::from_slice::<Value>(&output.stdout)
                .is_ok_and(|status| ready_status(&status))
        {
            return Ok(());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        thread::sleep(Duration::from_millis(20).min(remaining));
    }
}

fn ensure_daemon_alive(daemon: &mut Child) -> Result<(), String> {
    match daemon.try_wait() {
        Ok(None) => Ok(()),
        Ok(Some(status)) => Err(format!("fixture daemon exited before readiness: {status}")),
        Err(error) => Err(format!("could not inspect fixture daemon: {error}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::process::{Command, Stdio};

    #[test]
    fn readiness_requires_a_version_reply() {
        let mut status = json!({"ok":true,"data":{"running":true,"daemon_version":null}});
        assert!(!ready_status(&status));
        status["data"]["daemon_version"] = "".into();
        assert!(!ready_status(&status));
        status["data"]["daemon_version"] = "verified-daemon-build".into();
        assert!(ready_status(&status));
        status["data"]["running"] = false.into();
        assert!(!ready_status(&status));
    }

    #[test]
    fn startup_exit_reports_status_and_daemon_log() {
        let root = tempfile::tempdir().unwrap();
        let log = fs::File::create(root.path().join("daemon.log")).unwrap();
        let mut daemon = Command::new("/bin/sh")
            .env_clear()
            .stderr(Stdio::from(log))
            .args(["-c", "printf 'fixture startup failed\\n' >&2; exit 24"])
            .spawn()
            .unwrap();
        let status = daemon.wait().unwrap();
        assert_eq!(status.code(), Some(24));
        let error = wait_for_daemon(root.path(), &mut daemon).unwrap_err();
        assert!(
            error.contains(&format!("exited before readiness: {status}")),
            "{error}"
        );
        assert!(error.contains("fixture startup failed"), "{error}");
    }
}
