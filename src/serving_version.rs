//! Running the serving version's `cagents` in place of this one.
//!
//! An update replaces the service under chats and terminals that go on, and
//! what they start keeps calling the `cagents` it began with, by its full path
//! or by the `PATH` it inherited, for as long as it runs. Once the service and
//! that version have no protocol in common, its commands, hooks and tool servers
//! let the serving version's own `cagents` do their work, rather than fail in
//! the middle of an agent's turn. The same holds after going back to an older
//! version, for what the newer one started.
//!
//! What another version is started with therefore stays valid for good:
//! `--terminal-hook PROVIDER EVENT`, whose refusal a provider would take for a
//! verdict on its turn, and `--cagents-schedule-tools`, which has to answer a
//! `tools/call` that nothing came before. The environment is passed on as it
//! is, since it holds the agent's authority.

use crate::{
    pinned_process::peer_credentials,
    terminal_ipc::{
        any_version::{Ask, HELLO, Hello, ask_on},
        client_session::connect_until,
        local_daemon_socket_path, shares_a_protocol,
    },
    user_runtime::current_uid,
};
use std::{
    ffi::OsStr,
    fs, io,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

/// Enough for a service that is busy, and little beside what follows.
pub const WAIT: Duration = Duration::from_secs(2);

/// The serving version's `cagents`, when the service here and this version have
/// no protocol in common. `None` as well when there is no other one to run or the
/// service doesn't say within `wait`: then this one goes on, and reports what
/// it meets.
pub fn cli(wait: Duration) -> Option<PathBuf> {
    let own = crate::process::current_executable().ok()?;
    // Only an installation has versions side by side. A build runs its own
    // service and shouldn't ask it anything first.
    if own.parent()?.file_name() != Some(OsStr::new("bin")) {
        return None;
    }
    let deadline = Instant::now() + wait;
    let mut service = connect_until(&local_daemon_socket_path().ok()?, deadline, || false).ok()?;
    // What it names is run, so it has to be this person's own.
    if peer_credentials(&service).ok()?.uid != current_uid() {
        return None;
    }
    let hello = ask_on(&mut service, &Ask::new(HELLO), deadline)
        .ok()?
        .hello?;
    other_cli(&hello, &own)
}

fn other_cli(hello: &Hello, own: &Path) -> Option<PathBuf> {
    // A service that doesn't name its number hasn't said that it can't read
    // this one's.
    if hello.protocol == 0
        || shares_a_protocol(&(hello.oldest_protocol.into()..=hello.protocol.into()))
    {
        return None;
    }
    let tree = hello.tree.as_deref().filter(|tree| tree.is_absolute())?;
    // Resolved as `own` is, so that a version never starts itself again.
    let cli = fs::canonicalize(tree.join("bin/cagents")).ok()?;
    (cli != own && cli.is_file()).then_some(cli)
}

/// Goes on as `cli`, with this process's `arguments`, input and environment.
/// Returns only when it couldn't be started.
pub fn become_cli(cli: &Path, arguments: impl IntoIterator<Item = impl AsRef<OsStr>>) -> io::Error {
    let mut command = Command::new(cli);
    command.args(arguments);
    crate::install_guard::sanitize_child_environment(&mut command);
    command.exec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal_ipc::{OLDEST_PROTOCOL, PROTOCOL_VERSION};

    #[test]
    fn another_version_runs_only_when_the_service_cannot_read_this_one() {
        let root = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(root.path()).unwrap();
        let program = |version: &str| {
            let bin = root.join(version).join("bin");
            fs::create_dir_all(&bin).unwrap();
            fs::write(bin.join("cagents"), version).unwrap();
            bin.join("cagents")
        };
        let own = program("own");
        let serving = program("serving");
        let hello = |oldest_protocol, protocol, tree: &str| Hello {
            oldest_protocol,
            protocol,
            tree: Some(root.join(tree)),
            ..Hello::default()
        };

        let (before, after) = (OLDEST_PROTOCOL - 1, PROTOCOL_VERSION + 1);
        for (oldest, newest) in [
            (after, after),
            (after, after + 3),
            (before, before),
            (333, 333),
        ] {
            assert_eq!(
                other_cli(&hello(oldest, newest, "serving"), &own),
                Some(serving.clone()),
                "{oldest}..={newest}"
            );
        }
        for (oldest, newest) in [
            (OLDEST_PROTOCOL, OLDEST_PROTOCOL),
            (333, PROTOCOL_VERSION),
            (PROTOCOL_VERSION, PROTOCOL_VERSION),
            (before, after),
            (PROTOCOL_VERSION, after),
            (before, PROTOCOL_VERSION),
            (0, 0),
        ] {
            assert_eq!(
                other_cli(&hello(oldest, newest, "serving"), &own),
                None,
                "{oldest}..={newest}"
            );
        }

        // Itself, however it is reached, and what isn't there.
        std::os::unix::fs::symlink("own", root.join("current")).unwrap();
        for tree in ["own", "current", "removed"] {
            assert_eq!(other_cli(&hello(after, after, tree), &own), None, "{tree}");
        }
        for tree in [None, Some(PathBuf::from("serving"))] {
            let nameless = Hello {
                tree,
                ..hello(after, after, "serving")
            };
            assert_eq!(other_cli(&nameless, &own), None);
        }
    }
}
