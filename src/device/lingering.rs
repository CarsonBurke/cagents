//! Whether a device lets an account's programs run on once it is signed out.
//!
//! On Linux the background service and what it runs belong to the account's
//! systemd user manager, which logind stops soon after the account's last
//! sign-out: 10 seconds, unless `UserStopDelaySec=` says otherwise. An SSH
//! connection that ends is such a sign-out. Only with lingering on does the
//! user manager, and the work in it, stay.
use super::*;

/// The command that turns lingering on for the account it runs as. systemd
/// allows that without an administrator, unless the device's own policy says
/// otherwise or it has no polkit to ask.
const TURN_ON: &str = "loginctl --no-ask-password enable-linger";

/// The same, as a person would type it.
pub const COMMAND: &str = "loginctl enable-linger";

/// Whether saved device `name` keeps this account's programs running while it
/// is signed out, or `None` where that isn't known: it couldn't be asked, it
/// isn't Linux, or its cagents doesn't say.
pub fn keeps_programs(name: &str) -> Option<bool> {
    let device = saved(name).ok().flatten()?;
    let output = run_cli(&device, "--json daemon boot status", Vec::new()).ok()?;
    output.success.then(|| reported(&output.stdout)).flatten()
}

/// The answer in what `daemon boot status` printed. The account's shell may
/// have printed something before it.
fn reported(printed: &[u8]) -> Option<bool> {
    let printed = String::from_utf8_lossy(printed);
    let answer = printed.lines().rev().find(|line| line.starts_with('{'))?;
    serde_json::from_str::<serde_json::Value>(answer).ok()?["data"]["linger"].as_bool()
}

/// Has saved device `name` keep this account's programs running while it is
/// signed out, or says why not and what to do.
pub fn keep_programs(name: &str) -> Result<(), String> {
    let device = saved(name)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("{name} is no longer one of your devices."))?;
    let output = run_command(&device, TURN_ON.into(), Vec::new())
        .map_err(|error| format!("Couldn't ask {name}: {error}."))?;
    if output.success {
        Ok(())
    } else {
        Err(refusal(
            name,
            &device.host,
            output.exit_code,
            &output.stderr,
        ))
    }
}

fn refusal(name: &str, host: &str, exit: Option<i32>, stderr: &[u8]) -> String {
    let said = String::from_utf8_lossy(stderr);
    // SSH's own failure, before anything ran there.
    if exit == Some(255) {
        let reason =
            ssh_diagnostics::ssh_reason(&said).unwrap_or_else(|| "the SSH connection ended".into());
        return format!(
            "Couldn't reach {name}: {reason}. {}",
            ssh_diagnostics::ssh_remedy(&reason, host)
        );
    }
    // Its own words tell a policy from a missing `loginctl`, which end alike.
    tracing::warn!(
        device = name,
        ?exit,
        said = ?crate::process::readable_lines(stderr).collect::<Vec<_>>(),
        "the device couldn't turn lingering on"
    );
    // An administrator's own account isn't the one to name. Only the saved
    // address can say which is: nothing the device prints goes in a command.
    match account(host) {
        Some(account) => format!(
            "{name} couldn't turn it on. Ask an administrator of {name} to run this there: `sudo {COMMAND} {account}`"
        ),
        None => format!(
            "{name} couldn't turn it on. Ask an administrator of {name} to run this there, with the name of your account in place of ACCOUNT: `sudo {COMMAND} ACCOUNT`"
        ),
    }
}

/// The account in a saved `user@host`, when it is a plain name.
fn account(host: &str) -> Option<&str> {
    let (account, _) = host.rsplit_once('@')?;
    (account.starts_with(|first: char| first.is_ascii_alphanumeric() || first == '_')
        && account
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte)))
    .then_some(account)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_device_says_whether_programs_outlast_a_sign_out() {
        let status = |linger: &str| {
            reported(
                format!(
                    "Welcome back\n{{\"command\":\"daemon.boot\",\"data\":{{\"enabled\":false,\"linger\":{linger}}},\"ok\":true}}\n"
                )
                .as_bytes(),
            )
        };
        assert_eq!(status("true"), Some(true));
        assert_eq!(status("false"), Some(false));
        // Its `loginctl` didn't say, or its cagents reports no such thing.
        assert_eq!(status("null"), None);
        assert_eq!(reported(b"{\"ok\":true,\"data\":{}}"), None);
        assert_eq!(reported(b""), None);
    }

    #[test]
    fn a_refusal_says_what_an_administrator_runs_and_a_lost_connection_does_not() {
        let refused = refusal(
            "studio",
            "me@studio",
            Some(1),
            b"Could not enable linger: Access denied\n",
        );
        assert!(
            refused.starts_with("studio couldn't turn it on."),
            "{refused}"
        );
        assert!(
            refused.ends_with("`sudo loginctl enable-linger me`"),
            "{refused}"
        );
        // A host alias doesn't say which account it is, nor does a name that a
        // shell would read as more than one.
        for host in ["studio", "me;reboot@studio", "-x@studio", "@studio"] {
            let refused = refusal("studio", host, Some(1), b"Access denied\n");
            assert!(
                refused.ends_with("`sudo loginctl enable-linger ACCOUNT`"),
                "{refused}"
            );
        }
        let lost = refusal(
            "studio",
            "me@studio",
            Some(255),
            b"ssh: connect to host studio port 22: No route to host\r\n",
        );
        assert!(
            lost.contains("No route to host") && !lost.contains("sudo"),
            "{lost}"
        );
    }
}
