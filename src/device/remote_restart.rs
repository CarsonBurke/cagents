//! Restarting a device's daemon from its window. A daemon that no longer
//! answers can't be asked through the device bridge, which only leads to it,
//! so this runs the device's own `cagents daemon restart` over SSH. What the
//! device replies is shown to a person or handed back to it, never run here.

use super::{
    Device, lone_ssh, remote_cli_command,
    ssh_diagnostics::{ssh_reason, telling_lines},
};
use crate::daemon::restart::{CHECK_ARGUMENTS, CONFIRM_ARGUMENTS, Review};
use serde_json::Value;
use std::{
    process::{ExitStatus, Stdio},
    time::Duration,
};
use tokio::io::{AsyncRead, AsyncReadExt};

/// SSH has fifteen seconds to connect, then the device's CLI waits an ordinary
/// request's time for a daemon that may not answer.
const REVIEW_TIMEOUT: Duration = Duration::from_secs(30);
/// Past the time a daemon is given to exit, restoring what it hosted
/// can take as long as its conversations are many.
const RESTART_TIMEOUT: Duration = Duration::from_secs(120);
/// A reply is one JSON line; a login shell can print around it.
const REPLY_BYTES: u64 = 64 * 1024;

/// What a restart of `device`'s daemon would stop. Changes nothing there.
pub async fn review(device: &Device) -> Result<Review, String> {
    let reply = run(device, CHECK_ARGUMENTS, REVIEW_TIMEOUT).await?;
    read_review(&device.name, &reply)
}

/// Stops the daemon `review` named on `device`, and starts one again.
pub async fn restart(device: &Device, daemon: &str) -> Result<(), String> {
    if !names_a_daemon(daemon) {
        return Err(unreadable(&device.name));
    }
    let arguments = format!("{CONFIRM_ARGUMENTS} {daemon}");
    let reply = run(device, &arguments, RESTART_TIMEOUT).await?;
    data(&device.name, &reply).map(drop)
}

struct Reply {
    status: ExitStatus,
    stdout: String,
    stderr: String,
}

async fn run(device: &Device, arguments: &str, limit: Duration) -> Result<Reply, String> {
    let name = &device.name;
    let failed = |error: std::io::Error| format!("Couldn't run SSH to reach {name}: {error}");
    let mut command = lone_ssh();
    command
        .args([
            "--",
            &device.host,
            &remote_cli_command(&device.executable, arguments),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = tokio::process::Command::from(command)
        .kill_on_drop(true)
        .spawn()
        .map_err(failed)?;
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let finished = async {
        let (stdout, stderr) = tokio::try_join!(bounded(stdout), bounded(stderr))?;
        Ok::<_, std::io::Error>(Reply {
            status: child.wait().await?,
            stdout,
            stderr,
        })
    };
    match tokio::time::timeout(limit, finished).await {
        Ok(reply) => reply.map_err(failed),
        Err(_) => Err(format!(
            "{name} didn't finish within {} seconds. It may still be working on it.",
            limit.as_secs()
        )),
    }
}

/// Keeps the first [`REPLY_BYTES`] and drains the rest, so a device that
/// writes without end meets the timeout rather than this computer's memory.
async fn bounded(mut from: impl AsyncRead + Unpin) -> std::io::Result<String> {
    let mut kept = Vec::new();
    (&mut from).take(REPLY_BYTES).read_to_end(&mut kept).await?;
    tokio::io::copy(&mut from, &mut tokio::io::sink()).await?;
    Ok(String::from_utf8_lossy(&kept).into_owned())
}

fn read_review(name: &str, reply: &Reply) -> Result<Review, String> {
    let review: Review =
        serde_json::from_value(data(name, reply)?).map_err(|_| unreadable(name))?;
    if review
        .daemon
        .as_deref()
        .is_some_and(|daemon| !names_a_daemon(daemon))
    {
        return Err(unreadable(name));
    }
    Ok(review)
}

/// The `data` of a command that succeeded, or why it didn't.
fn data(name: &str, reply: &Reply) -> Result<Value, String> {
    if reply.status.success() {
        return document(&reply.stdout)
            .filter(|document| document["ok"] == true)
            .map(|mut document| document["data"].take())
            .ok_or_else(|| unreadable(name));
    }
    if let Some(document) = document(&reply.stderr) {
        let error = &document["error"];
        return Err(match error["message"].as_str() {
            // What a CLI without the command says of its arguments.
            _ if error["kind"] == "usage" => format!(
                "{name} runs an older cagents that can't be restarted from this computer. On {name}, in a terminal outside cagents, run `cagents daemon stop-for-rebuild --including-subagents`, which ends every chat and terminal there, then start the background service again from here."
            ),
            Some(message) => said(message),
            None => unreadable(name),
        });
    }
    if reply.status.code() == Some(255) {
        return Err(match ssh_reason(&reply.stderr) {
            Some(reason) => format!("{name} can't be reached over SSH: {reason}"),
            None => format!("The SSH connection to {name} closed before it answered."),
        });
    }
    Err(match telling_lines(&reply.stderr).next_back() {
        Some(line) => format!("{name} couldn't run cagents: {}", said(line)),
        None => format!("{name} couldn't run cagents ({}).", reply.status),
    })
}

/// A device's own words, as one line a dialog can hold.
fn said(text: &str) -> String {
    crate::notifications::presentation::line(text, 500)
}

/// The CLI's JSON document, which a shell's own words can surround.
fn document(output: &str) -> Option<Value> {
    output
        .lines()
        .rev()
        .filter(|line| line.starts_with('{'))
        .find_map(|line| serde_json::from_str(line).ok())
}

/// The name goes back to the device inside a command line its shell reads.
fn names_a_daemon(daemon: &str) -> bool {
    !daemon.is_empty()
        && daemon.len() <= 128
        && !daemon.starts_with('-')
        && daemon
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.:".contains(&byte))
}

fn unreadable(name: &str) -> String {
    format!("{name} replied with something this computer can't read.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt as _;

    fn reply(code: i32, stdout: &str, stderr: &str) -> Reply {
        Reply {
            status: ExitStatus::from_raw(code << 8),
            stdout: stdout.into(),
            stderr: stderr.into(),
        }
    }

    #[test]
    fn a_devices_review_is_read_past_what_its_shell_prints() {
        let review = read_review(
            "build-host",
            &reply(
                0,
                "Welcome\n{\"ok\":true,\"command\":\"daemon.restart\",\"data\":{\"daemon\":\"ab-12\",\"sessions\":3,\"background_subagents\":1}}\n",
                "",
            ),
        )
        .unwrap();
        assert_eq!(review.daemon.as_deref(), Some("ab-12"));
        assert_eq!(review.sessions, Some(3));
        assert_eq!(review.background_subagents, Some(1));
    }

    #[test]
    fn a_daemon_name_that_a_shell_could_run_is_refused() {
        for daemon in ["", "a b", "a;reboot", "$(id)", "--check", "a\nb"] {
            assert!(!names_a_daemon(daemon), "{daemon:?}");
        }
        let hostile = "{\"ok\":true,\"data\":{\"daemon\":\"x; touch /tmp/y\"}}";
        assert!(read_review("build-host", &reply(0, hostile, "")).is_err());
        assert!(names_a_daemon("0b7c6f1e-6f7e-4b43-9d6e-2f3a1c0d9e8f"));
    }

    #[test]
    fn each_failure_says_what_the_person_can_do() {
        let error = |reply| data("build-host", &reply).unwrap_err();
        let older = error(reply(
            2,
            "",
            "{\"ok\":false,\"error\":{\"kind\":\"usage\",\"message\":\"unrecognized subcommand\"}}\n",
        ));
        assert!(older.contains("runs an older cagents"), "{older}");
        assert!(
            older.contains("cagents daemon stop-for-rebuild --including-subagents"),
            "{older}"
        );
        assert_eq!(
            error(reply(
                1,
                "",
                "a warning\n{\"ok\":false,\"error\":{\"kind\":\"daemon_changed\",\"message\":\"It changed.\"}}\n",
            )),
            "It changed."
        );
        let long = format!(
            "{{\"error\":{{\"kind\":\"x\",\"message\":\"\\u001b[31mNo\\n{}\"}}}}",
            "o".repeat(9000)
        );
        let long = error(reply(1, "", &long));
        assert!(long.starts_with("No oo"), "{long}");
        assert_eq!(long.chars().count(), 500);
        let unreachable = error(reply(
            255,
            "",
            "ssh: connect to host build-host port 22: No route to host\n",
        ));
        assert!(unreachable.starts_with("build-host can't be reached over SSH: "));
        assert_eq!(
            error(reply(127, "", "sh: cagents: not found\n")),
            "build-host couldn't run cagents: sh: cagents: not found"
        );
        let silent = error(reply(
            1,
            "",
            "Control socket connect(/run/cm-build-host): Connection refused\n",
        ));
        assert!(
            silent.starts_with("build-host couldn't run cagents ("),
            "{silent}"
        );
        assert!(error(reply(0, "nothing\n", "")).contains("can't read"));
    }

    #[tokio::test]
    async fn an_endless_reply_keeps_only_its_start() {
        let endless = tokio::io::repeat(b'x').take(REPLY_BYTES * 3);
        assert_eq!(bounded(endless).await.unwrap().len() as u64, REPLY_BYTES);
    }
}
