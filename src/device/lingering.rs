//! Whether a device lets an account's programs run on once it is signed out.
//!
//! On Linux the background service and what it runs belong to the account's
//! systemd user manager, which logind stops soon after the account's last
//! sign-out: 10 seconds, unless `UserStopDelaySec=` says otherwise. An SSH
//! connection that ends is such a sign-out. Only with lingering on does the
//! user manager, and the work in it, stay.
use super::*;

/// Turns lingering on for the account it runs as. systemd allows that without
/// an administrator, unless the device's own policy says otherwise or it has
/// no polkit to ask. It checks that before it looks whether lingering is on
/// already, as it is once an administrator has turned it on, so a refusal
/// counts only while lingering is off.
const TURN_ON: &str = r#"loginctl --no-ask-password enable-linger && exit
refused=$?
[ "$(loginctl show-user "$(id -u)" -p Linger 2>/dev/null)" = Linger=yes ] || exit "$refused"
"#;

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

/// Asks logind, in a form that doesn't change with the language, whether the
/// account lingers and how it is signed in. The marker sets the answer apart
/// from what the account's shell printed. A session that ends meanwhile is
/// left out.
const SIGN_INS: &str = r#"export LC_ALL=C
uid=$(id -u) || exit
user=$(loginctl show-user "$uid" -p Linger -p Sessions) || exit
echo cagents-sign-ins
printf '%s\n' "$user"
for session in $(printf '%s\n' "$user" | sed -n 's/^Sessions=//p'); do
    echo
    loginctl show-session "$session" -p Remote -p Class -p State || :
done
"#;

/// What becomes of the work on a device once this computer's connection to it
/// ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AfterDisconnect {
    /// Lingering is on, so it goes on.
    Kept,
    /// Lingering is off, and no one is signed in as the account at the device
    /// itself, so it ends.
    Stopped,
    /// Nothing says that it would end. Someone may be signed in at the device
    /// for now, an earlier sign-in may have left a program running, or it
    /// can't tell.
    Unclear,
}

/// Asks saved device `name` what becomes of the work there once this computer
/// disconnects, or `None` when no answer came.
pub fn after_disconnect(name: &str) -> Option<AfterDisconnect> {
    let device = saved(name).ok().flatten()?;
    let output = run_command(&device, "sh -s".into(), SIGN_INS.into()).ok()?;
    answered(output.success, output.exit_code, &output.stdout)
}

/// The answer in how [`SIGN_INS`] ended and what it printed. SSH's own
/// failure, 255, isn't one; that the device can't run it is.
fn answered(success: bool, exit: Option<i32>, printed: &[u8]) -> Option<AfterDisconnect> {
    if success {
        Some(read_sign_ins(&String::from_utf8_lossy(printed)))
    } else {
        exit.filter(|exit| *exit != 255)
            .map(|_| AfterDisconnect::Unclear)
    }
}

fn read_sign_ins(printed: &str) -> AfterDisconnect {
    let Some((_, answer)) = printed.rsplit_once("cagents-sign-ins\n") else {
        return AfterDisconnect::Unclear;
    };
    let mut parts = answer.split("\n\n");
    let user = parts.next().unwrap_or_default();
    let lingers = |answer: &str| user.lines().any(|line| line == answer);
    if lingers("Linger=yes") {
        return AfterDisconnect::Kept;
    }
    // systemd lists its own user manager as a session too. Without a sign-in
    // of ours, SSH there doesn't tell logind of one, nor of its end.
    let sign_ins: Vec<&str> = parts
        .filter(|session| session.lines().any(|line| line.starts_with("Class=user")))
        .collect();
    if lingers("Linger=no")
        && !sign_ins.is_empty()
        && sign_ins
            .iter()
            .all(|session| session.lines().any(|line| line == "Remote=yes"))
        // One that was signed out of stays, with the user manager, for as
        // long as a program it started runs, such as tmux.
        && !sign_ins
            .iter()
            .any(|session| session.lines().any(|line| line == "State=closing"))
    {
        AfterDisconnect::Stopped
    } else {
        AfterDisconnect::Unclear
    }
}

/// Holds an empty file, named by its ID, for each device whose offer to keep
/// programs running was dismissed on this computer.
fn left_directory() -> io::Result<PathBuf> {
    crate::instance::project_dirs()
        .map(|dirs| dirs.data_dir().join("devices-left-stopping"))
        .ok_or_else(|| io::Error::other("data directory unavailable"))
}

/// Whether the person dismissed the offer to have this device keep programs.
pub fn left_as_is(id: DeviceId) -> bool {
    left_directory().is_ok_and(|directory| left_in(&directory, id))
}

/// Remembers that they did.
pub fn leave_as_is(id: DeviceId) -> io::Result<()> {
    leave_in(&left_directory()?, id)
}

fn left_in(directory: &Path, id: DeviceId) -> bool {
    fs::symlink_metadata(directory.join(id.to_string())).is_ok()
}

fn leave_in(directory: &Path, id: DeviceId) -> io::Result<()> {
    crate::secure_file::prepare_private_directory(directory)?;
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(directory.join(id.to_string()))
    {
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => Err(error),
        _ => Ok(()),
    }
}

/// Has saved device `name` keep this account's programs running while it is
/// signed out, or says why not and what to do.
pub fn keep_programs(name: &str) -> Result<(), String> {
    let device = saved(name)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("{name} is no longer one of your devices."))?;
    let output = run_command(&device, "sh -s".into(), TURN_ON.into())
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
    // SSH's own failure, or its end by a signal or for taking too long, says
    // nothing of what the device would do.
    if matches!(exit, None | Some(255)) {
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
            "{name} couldn't do that. Ask an administrator of {name} to run this there: `sudo {COMMAND} {account}`"
        ),
        None => format!(
            "{name} couldn't do that. Ask an administrator of {name} to run this there, with the name of your account in place of ACCOUNT: `sudo {COMMAND} ACCOUNT`"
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
    fn work_ends_with_the_connection_only_when_nothing_else_keeps_it() {
        let answer = |linger: &str, sessions: &[&str]| {
            let mut printed =
                format!("Welcome back\ncagents-sign-ins\nLinger={linger}\nSessions=1 2\n");
            for session in sessions {
                printed += &format!("\n{session}\n");
            }
            read_sign_ins(&printed)
        };
        let ours = "Remote=yes\nClass=user\nState=active";
        let manager = "Remote=no\nClass=manager\nState=active";
        assert_eq!(answer("no", &[ours]), AfterDisconnect::Stopped);
        assert_eq!(answer("no", &[manager, ours]), AfterDisconnect::Stopped);
        assert_eq!(answer("yes", &[ours]), AfterDisconnect::Kept);
        // Someone sits at the device, signed in as the account.
        let screen = "Remote=no\nClass=user\nState=online";
        assert_eq!(answer("no", &[ours, screen]), AfterDisconnect::Unclear);
        // An earlier sign-in's tmux keeps the user manager, and all in it.
        let left = "Remote=yes\nClass=user\nState=closing";
        assert_eq!(answer("no", &[ours, left]), AfterDisconnect::Unclear);
        // A session that ended while it was asked about.
        assert_eq!(answer("no", &["", ours]), AfterDisconnect::Stopped);
        // SSH there doesn't tell logind who signs in.
        assert_eq!(answer("no", &[manager]), AfterDisconnect::Unclear);
        assert_eq!(read_sign_ins("Linger=no\n"), AfterDisconnect::Unclear);
        assert_eq!(read_sign_ins(""), AfterDisconnect::Unclear);
    }

    #[test]
    fn a_lost_connection_is_no_answer_and_a_device_that_cannot_tell_is_one() {
        let lingers = b"cagents-sign-ins\nLinger=yes\nSessions=1\n";
        assert_eq!(
            answered(true, Some(0), lingers),
            Some(AfterDisconnect::Kept)
        );
        // A device without `loginctl`.
        assert_eq!(
            answered(false, Some(127), b""),
            Some(AfterDisconnect::Unclear)
        );
        assert_eq!(answered(false, Some(255), b""), None);
        // It was stopped for taking too long.
        assert_eq!(answered(false, None, b""), None);
    }

    /// Runs the question with a stand-in for `loginctl`, whose session 1 ends
    /// before it is asked about.
    #[cfg(unix)]
    #[test]
    fn a_session_that_ends_meanwhile_leaves_the_answer_clear() {
        for sessions in ["1 2", "2 1"] {
            let output = Command::new("sh")
                .arg("-c")
                .arg(format!(
                    "loginctl() {{\ncase \"$1 $2\" in\n\
                     'show-session 1') return 1 ;;\n\
                     'show-session 2') printf 'Remote=yes\\nClass=user\\nState=active\\n' ;;\n\
                     *) printf 'Linger=no\\nSessions={sessions}\\n' ;;\n\
                     esac\n}}\n{SIGN_INS}"
                ))
                .output()
                .unwrap();
            assert_eq!(
                answered(
                    output.status.success(),
                    output.status.code(),
                    &output.stdout
                ),
                Some(AfterDisconnect::Stopped),
                "{sessions}"
            );
        }
    }

    /// Runs what the button does with a stand-in for `loginctl`.
    #[cfg(unix)]
    #[test]
    fn a_refusal_counts_only_while_lingering_is_off() {
        let run = |answer: &str, linger: &str| {
            let output = Command::new("sh")
                .arg("-c")
                .arg(format!(
                    "loginctl() {{\ncase \"$*\" in\n*enable-linger) {answer} ;;\n*) echo Linger={linger} ;;\nesac\n}}\n{TURN_ON}"
                ))
                .output()
                .unwrap();
            (
                output.status.code(),
                String::from_utf8(output.stderr).unwrap(),
            )
        };
        let refuses = "echo Access denied >&2; return 4";
        let denied = "Access denied\n".to_owned();
        assert_eq!(run("return 0", "yes"), (Some(0), String::new()));
        // An administrator has turned it on meanwhile.
        assert_eq!(run(refuses, "yes"), (Some(0), denied.clone()));
        assert_eq!(run(refuses, "no"), (Some(4), denied));
    }

    #[test]
    fn a_dismissed_offer_is_remembered_for_its_device_alone() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("left");
        let id = "b6fee368-3b3e-415a-b33b-5c271ed98ba6".parse().unwrap();
        let other = "6affbec6-604a-4dab-a8fe-ec78ba8ab341".parse().unwrap();
        assert!(!left_in(&directory, id));
        leave_in(&directory, id).unwrap();
        leave_in(&directory, id).unwrap();
        assert!(left_in(&directory, id));
        assert!(!left_in(&directory, other));
    }

    #[test]
    fn a_refusal_says_what_an_administrator_runs_and_a_lost_connection_does_not() {
        let refused = refusal(
            "studio",
            "me@studio",
            Some(1),
            b"Could not enable linger: Access denied\n",
        );
        assert!(refused.starts_with("studio couldn't do that."), "{refused}");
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
        let ended = refusal("studio", "me@studio", None, b"");
        assert!(
            ended.starts_with("Couldn't reach studio") && !ended.contains("sudo"),
            "{ended}"
        );
    }
}
