//! The graphical session's variables for a daemon started at boot.
//!
//! A daemon the boot unit started holds the systemd user manager's
//! environment from before anyone logged in. A graphical login then imports
//! its display, desktop and agent variables into the user manager
//! (`dbus-update-activation-environment --systemd`, `systemctl --user
//! import-environment`). So each terminal and native agent such a daemon
//! launches takes those variables from the user manager as it is now, rather
//! than from the daemon's own environment at boot.
//!
//! Only [`crate::instance::GRAPHICAL_SESSION_VARIABLES`]: the rest of the user
//! manager's environment is not the session's, and the daemon's own `PATH`
//! and the like stay as they are.
use std::{
    io::Read,
    process::{Command, Stdio},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

/// The session variables the user manager has now, when this daemon was
/// started at boot. `None` for any other daemon, whose own environment is the
/// login's, and while the user manager cannot say. One the user manager lacks
/// is absent, so the launch keeps the daemon's own value.
pub fn from_user_manager() -> Option<Vec<(String, String)>> {
    if !crate::instance::daemon_started_at_boot() {
        return None;
    }
    let reading = cached(Instant::now(), current);
    if reading.is_none() && !UNAVAILABLE_REPORTED.swap(true, Ordering::Relaxed) {
        tracing::warn!(
            "the user manager's environment is unavailable; launches keep the daemon's display and agent variables until it answers"
        );
    }
    Some(session_variables(&reading?))
}

static UNAVAILABLE_REPORTED: AtomicBool = AtomicBool::new(false);

/// `NAME=value` entries narrowed to the session variables, in their order.
fn session_variables(environment: &[String]) -> Vec<(String, String)> {
    crate::instance::GRAPHICAL_SESSION_VARIABLES
        .iter()
        .filter_map(|name| {
            environment.iter().find_map(|entry| {
                entry
                    .strip_prefix(name)
                    .and_then(|rest| rest.strip_prefix('='))
                    .map(|value| ((*name).to_owned(), value.to_owned()))
            })
        })
        .collect()
}

/// How long one reading serves the launches that start after it, such as a
/// window's restored panes, which would otherwise each ask in turn.
const FRESH: Duration = Duration::from_secs(1);
/// How long a failed reading stands, so a wedged bus costs one deadline
/// rather than one per launch.
const FAILED_FRESH: Duration = Duration::from_secs(10);
/// The whole reading's limit. busctl's own timeout bounds each of its calls,
/// not the process.
const DEADLINE: Duration = Duration::from_secs(2);

/// The last reading, or a new one from `read` once it is stale. Concurrent
/// launches wait for the one reading in progress rather than start their own.
fn cached(now: Instant, read: impl FnOnce() -> Option<Vec<String>>) -> Option<Vec<String>> {
    static LAST: Mutex<Option<(Instant, Option<Vec<String>>)>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    cached_in(&mut last, now, read)
}

fn cached_in(
    last: &mut Option<(Instant, Option<Vec<String>>)>,
    now: Instant,
    read: impl FnOnce() -> Option<Vec<String>>,
) -> Option<Vec<String>> {
    if let Some((at, reading)) = last.as_ref() {
        let fresh = if reading.is_some() {
            FRESH
        } else {
            FAILED_FRESH
        };
        if now.saturating_duration_since(*at) < fresh {
            return reading.clone();
        }
    }
    let reading = read();
    if reading.is_some() {
        UNAVAILABLE_REPORTED.store(false, Ordering::Relaxed);
    }
    *last = Some((now, reading.clone()));
    reading
}

/// The user manager's `Environment` property, `NAME=value` entries.
///
/// Read through `busctl`, as process scopes are, from the user's own manager
/// rather than whatever bus the daemon's environment names. The property is
/// a string array, so values need no unquoting, unlike `systemctl
/// show-environment`'s output.
///
/// The user manager's runtime directory is the user's own, not the
/// isolated one a development or test daemon may have in `XDG_RUNTIME_DIR`.
fn current() -> Option<Vec<String>> {
    let mut child = Command::new("busctl")
        .env(
            "XDG_RUNTIME_DIR",
            format!("/run/user/{}", crate::daemon::current_uid()),
        )
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .args([
            "--user",
            "--timeout=2s",
            "--json=short",
            "get-property",
            "org.freedesktop.systemd1",
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
            "Environment",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    // Read beside the wait, so a large environment cannot fill the pipe and
    // stall busctl before it exits.
    let reader = std::thread::Builder::new()
        .name("cagents-manager-env".into())
        .spawn(move || {
            let mut output = Vec::new();
            stdout.read_to_end(&mut output).map(|_| output)
        })
        .ok();
    let deadline = Instant::now() + DEADLINE;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            _ => {
                // Not yet reaped, so the PID is still this child's.
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let output = reader?.join().ok()?.ok()?;
    status.filter(|status| status.success())?;
    parse(&output)
}

/// `busctl --json` prints a property as `{"type":"as","data":[...]}`.
fn parse(output: &[u8]) -> Option<Vec<String>> {
    #[derive(serde::Deserialize)]
    struct Property {
        r#type: String,
        data: Vec<String>,
    }
    serde_json::from_slice::<Property>(output)
        .ok()
        .filter(|property| property.r#type == "as")
        .map(|property| property.data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_reading_serves_launches_close_behind_it() {
        let start = Instant::now();
        let mut last = None;
        let reading = || Some(vec!["DISPLAY=:0".to_owned()]);
        assert_eq!(cached_in(&mut last, start, reading), reading());
        // Within a second the reading stands; `read` is not called.
        let unread = || -> Option<Vec<String>> { panic!("read again") };
        assert_eq!(
            cached_in(&mut last, start + Duration::from_millis(500), unread),
            reading()
        );
        assert_eq!(
            cached_in(&mut last, start + Duration::from_secs(2), || None),
            None
        );
        // A failure stands longer, so a wedged bus is asked once.
        assert_eq!(
            cached_in(&mut last, start + Duration::from_secs(8), unread),
            None
        );
        assert_eq!(
            cached_in(&mut last, start + Duration::from_secs(13), reading),
            reading()
        );
    }

    #[test]
    fn busctl_output_is_read_as_entries() {
        let output = br#"{"type":"as","data":["HOME=/home/u","DISPLAY=:0","ODD=a b=\"c\""]}"#;
        assert_eq!(
            parse(output),
            Some(vec![
                "HOME=/home/u".to_owned(),
                "DISPLAY=:0".to_owned(),
                "ODD=a b=\"c\"".to_owned(),
            ])
        );
        assert_eq!(parse(br#"{"type":"s","data":"x"}"#), None);
        assert_eq!(parse(b"Failed to connect"), None);
    }

    #[test]
    fn only_the_session_variables_are_taken() {
        let pairs = |entries: &[(&str, &str)]| {
            entries
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            session_variables(&[
                "PATH=/manager/bin".to_owned(),
                "WAYLAND_DISPLAYX=manager".to_owned(),
                "NIRI_SOCKET=/run/user/1000/niri.sock".to_owned(),
                "DISPLAY=:0".to_owned(),
                "XDG_SESSION_TYPE=wayland".to_owned(),
            ]),
            pairs(&[
                ("DISPLAY", ":0"),
                ("XDG_SESSION_TYPE", "wayland"),
                ("NIRI_SOCKET", "/run/user/1000/niri.sock"),
            ])
        );
    }
}
