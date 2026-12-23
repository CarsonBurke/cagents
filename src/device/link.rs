//! Devices reached through `cagents-link`'s tunnel rather than an address SSH
//! finds: computers someone paired with this one.
//!
//! SSH still makes the connection and both ends still prove who they are to
//! it, so everything above the SSH command works as for any other device.
//! What differs is here: such a device's `host` is an alias made of the other
//! computer's ID, for which SSH reads none of the user's configuration, runs
//! the tunnel as its ProxyCommand, and trusts exactly the keys that were
//! exchanged while pairing.
use super::*;
pub use cagents_link::PeerId;
use cagents_link::{
    failure::{Failure, reported},
    link as saved,
};
use serde_json::value::RawValue;

/// Starts the `host` of a paired device. No name anyone can register or
/// configure has 64 hexadecimal digits after it by accident.
const ALIAS: &str = "cagents-link.";
/// The carrier's `kind` in `devices.json`.
const KIND: &str = "ssh-over-iroh";

#[derive(Serialize, Deserialize)]
struct SavedCarrier {
    kind: String,
    endpoint: PeerId,
}

/// The `host` of a device paired with the computer `peer`.
pub(super) fn host(peer: PeerId) -> String {
    format!("{ALIAS}{peer}")
}

/// The computer a device's `host` stands for, if the device is a paired one.
pub(super) fn peer(host: &str) -> Option<PeerId> {
    host.strip_prefix(ALIAS)?.parse().ok()
}

/// The computer a saved profile's `carrier` names, if it is one of these.
pub(super) fn carried(carrier: &RawValue) -> Option<PeerId> {
    serde_json::from_str::<SavedCarrier>(carrier.get())
        .ok()
        .filter(|carrier| carrier.kind == KIND)
        .map(|carrier| carrier.endpoint)
}

/// What a profile for `peer` saves as its `carrier`, in place of a `host`.
pub(super) fn carrier(peer: PeerId) -> serde_json::Result<Box<RawValue>> {
    serde_json::value::to_raw_value(&SavedCarrier {
        kind: KIND.into(),
        endpoint: peer,
    })
}

/// Everything this computer keeps about the one it reaches as `peer`.
pub fn directory(peer: PeerId) -> io::Result<PathBuf> {
    Ok(links()?.join(peer.to_string()))
}

/// The directory of those directories.
pub fn links() -> io::Result<PathBuf> {
    crate::instance::project_dirs()
        .map(|dirs| dirs.data_dir().join("links"))
        .ok_or_else(|| io::Error::other("data directory unavailable"))
}

/// Everything about the computers that may reach this one.
pub fn access() -> io::Result<PathBuf> {
    crate::instance::project_dirs()
        .map(|dirs| dirs.data_dir().join("remote-access"))
        .ok_or_else(|| io::Error::other("data directory unavailable"))
}

/// Where `cagents-link` listens, in this instance's runtime directory.
pub fn socket(name: &str) -> io::Result<PathBuf> {
    let runtime =
        crate::instance::runtime_directory()?.join(crate::instance::runtime_subdirectory());
    crate::secure_file::prepare_private_directory(&runtime)?;
    let directory = runtime.join("links");
    crate::secure_file::prepare_private_directory(&directory)?;
    Ok(directory.join(format!("{name}.sock")))
}

/// Has SSH connect to `peer` through the tunnel, and trust only what pairing
/// saved.
pub(super) fn ssh_options(command: &mut Command, peer: PeerId) {
    // SSH runs the ProxyCommand with the user's shell, which may be one that
    // reads quotes differently.
    command.env("SHELL", "/bin/sh");
    // Nothing the user configured for other hosts applies here, least of all
    // forwarding an agent or offering other keys.
    command.args(["-F", "none"]);
    match options(peer) {
        Ok(options) => {
            for (name, value) in options {
                command.arg("-o").arg(format!("{name}={value}"));
            }
        }
        Err(error) => {
            tracing::warn!(%error, "cannot prepare the link to a paired computer");
            // Fails as a tunnel that did not start, and connects nowhere.
            command.args(["-o", "ProxyCommand=false", "-o", "ProxyUseFdpass=yes"]);
        }
    }
}

fn options(peer: PeerId) -> io::Result<Vec<(&'static str, String)>> {
    let directory = directory(peer)?;
    let mut options = vec![
        ("ProxyCommand", proxy_command(peer, &directory)?),
        ("ProxyUseFdpass", "yes".into()),
        ("IdentityFile", path_value(&directory.join(saved::SSH_KEY))?),
        ("IdentitiesOnly", "yes".into()),
        ("IdentityAgent", "none".into()),
        ("PreferredAuthentications", "publickey".into()),
        (
            "UserKnownHostsFile",
            path_value(&directory.join(saved::KNOWN_HOSTS))?,
        ),
        ("GlobalKnownHostsFile", "none".into()),
        ("StrictHostKeyChecking", "yes".into()),
        // What the other computer says its keys are now is not what the two
        // people confirmed.
        ("UpdateHostKeys", "no".into()),
    ];
    // Without the file the ProxyCommand fails first, and says so.
    if let Ok(link) = saved::Link::read(&directory) {
        options.push(("User", link.user));
    }
    Ok(options)
}

fn proxy_command(peer: PeerId, directory: &Path) -> io::Result<String> {
    let program = crate::companion::Product::Link.beside_current()?;
    let settings = crate::instance::settings_path()
        .ok_or_else(|| io::Error::other("settings directory unavailable"))?;
    // Shortened to fit a socket's address. Two paired computers would need
    // IDs alike in their first 64 bits to share it.
    let socket = socket(&peer.to_string()[..16])?;
    let mut line = format!("{} connect", quote(utf8(&program)?));
    for (name, path) in [
        ("--link", directory),
        ("--socket", &socket),
        ("--settings", &settings),
    ] {
        line.push_str(&format!(" {name} {}", quote(utf8(path)?)));
    }
    // As long as SSH keeps the connection it shares, and then as long again,
    // so that reconnecting finds the tunnel up.
    line.push_str(&format!(
        " --linger {}",
        shared_ssh::SHARED_MASTER_PERSIST_SECONDS
    ));
    Ok(line.replace('%', "%%"))
}

fn utf8(path: &Path) -> io::Result<&str> {
    path.to_str()
        .ok_or_else(|| io::Error::other(format!("{} is not UTF-8", path.display())))
}

/// A path as a value in SSH's configuration, which has quotes and `%` tokens
/// of its own.
fn path_value(path: &Path) -> io::Result<String> {
    let escaped = utf8(path)?
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%");
    Ok(format!("\"{escaped}\""))
}

/// Signs in to the device `device` over SSH and does nothing there, to find
/// out whether it can be used. The error is whole sentences.
pub fn try_sign_in(device: &Device) -> Result<(), String> {
    let output = plain_ssh(&device.host)
        .args(["--", &device.host, "exit 0"])
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("SSH could not be started here: {error}."))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(reason(&String::from_utf8_lossy(&output.stderr)))
    }
}

/// Why SSH through a tunnel failed before it reached cagents there, as whole
/// sentences that say what to do. SSH's own words for these name an alias and
/// files nobody chose.
pub(super) fn reason(stderr: &str) -> String {
    if let Some(reason) = reported(stderr) {
        return reason.to_string();
    }
    let says = |text: &str| stderr.contains(text);
    if says("Permission denied") {
        "its SSH server doesn't accept this computer's key. To pair them again, run `cagents remote-access invite` there and `cagents device pair` here.".into()
    } else if says("Host key verification failed") {
        "its SSH server isn't the one this computer was paired with. If its system was reinstalled, pair the two again.".into()
    } else if says("did not pass back a connection") {
        Failure::Broken.to_string()
    } else {
        match super::ssh_diagnostics::ssh_reason(stderr) {
            Some(reason) => format!("{reason}. Try again."),
            None => Failure::NoAnswer.to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id() -> PeerId {
        PeerId::new([0xa5; 32])
    }

    #[test]
    fn a_paired_devices_host_stands_for_its_computer_and_nothing_else_does() {
        assert_eq!(peer(&host(id())), Some(id()));
        for other in [
            "studio",
            "cagents-link.studio",
            "cagents-link.",
            &format!("me@{}", host(id())),
            &host(id()).to_uppercase(),
        ] {
            assert_eq!(peer(other), None, "{other}");
        }
        let saved = carrier(id()).unwrap();
        assert_eq!(carried(&saved), Some(id()));
        for other in [
            r#"{"kind":"ssh"}"#.to_owned(),
            r#"{"kind":"ssh-over-iroh"}"#.into(),
            format!(r#"{{"kind":"iroh","endpoint":"{}"}}"#, id()),
        ] {
            assert_eq!(carried(&RawValue::from_string(other).unwrap()), None);
        }
    }

    #[test]
    fn ssh_reads_paths_as_they_are() {
        assert_eq!(
            path_value(Path::new("/home/a b/100% \"x\"")).unwrap(),
            r#""/home/a b/100%% \"x\"""#
        );
    }

    #[test]
    fn every_failure_is_said_in_words_about_the_computers() {
        let ended = "proxy dialer did not pass back a connection\r\n";
        let refused = format!(
            "{}{}\n{ended}",
            cagents_link::failure::MARK,
            Failure::Refused
        );
        for (stderr, says) in [
            (refused.as_str(), Failure::Refused.to_string()),
            (ended, Failure::Broken.to_string()),
            ("", Failure::NoAnswer.to_string()),
        ] {
            assert_eq!(reason(stderr), says);
        }
        for (stderr, says) in [
            (
                "me@cagents-link.a5: Permission denied (publickey).\r\n",
                "key",
            ),
            ("Host key verification failed.\r\n", "paired with"),
            (
                "kex_exchange_identification: Connection closed by remote host\r\nConnection closed by UNKNOWN port 65535\r\n",
                "Try again",
            ),
        ] {
            let reason = reason(stderr);
            assert!(reason.contains(says), "{reason}");
            assert!(!reason.contains("cagents-link"), "{reason}");
        }
    }
}
