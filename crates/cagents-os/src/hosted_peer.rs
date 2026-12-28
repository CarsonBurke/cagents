//! Whether the process at the other end of a local socket runs inside a chat
//! or terminal cagents hosts, rather than being the person's own.
//!
//! Agents run as the person's user, so a user id alone doesn't tell them
//! apart. The daemon asks this of whoever connects to its socket, and the
//! browser host and the windows that share it ask it of each other.

#[cfg(all(target_os = "linux", feature = "peer-scope"))]
use std::fs;
use std::{ffi::OsStr, os::unix::ffi::OsStrExt, path::Path};
#[cfg(feature = "peer-scope")]
use std::{io, os::unix::net::UnixStream};

#[cfg(feature = "peer-scope")]
use crate::{
    pinned_process::{PeerCredentials, PinnedProcess},
    user_runtime::current_uid,
};

#[doc(hidden)]
pub const DAEMON_EXECUTABLE: &str = "cagentsd";
/// How far up a process tree a host is looked for.
#[doc(hidden)]
pub const MAX_ANCESTORS: usize = 1024;

/// Whether `executable`, as the kernel names a process's, is the daemon's.
#[doc(hidden)]
pub fn daemon_executable(executable: &Path) -> bool {
    executable
        .file_name()
        .map(OsStr::as_bytes)
        .is_some_and(|name| {
            name.strip_suffix(b" (deleted)").unwrap_or(name) == DAEMON_EXECUTABLE.as_bytes()
        })
}

#[cfg(feature = "peer-scope")]
enum Ancestor {
    Pinned(PinnedProcess),
    #[cfg(target_os = "macos")]
    Foreign(crate::pinned_process::ForeignAncestor),
}

#[cfg(feature = "peer-scope")]
impl Ancestor {
    fn open(
        pid: u32,
        #[cfg_attr(target_os = "linux", allow(unused_variables))] uid: u32,
    ) -> io::Result<Self> {
        match PinnedProcess::open(pid) {
            Ok(process) => Ok(Self::Pinned(process)),
            #[cfg(target_os = "macos")]
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                crate::pinned_process::ForeignAncestor::open(pid, uid).map(Self::Foreign)
            }
            Err(error) => Err(error),
        }
    }

    fn parent_pid(&self) -> io::Result<u32> {
        match self {
            Self::Pinned(process) => process.parent_pid(),
            #[cfg(target_os = "macos")]
            Self::Foreign(process) => process.parent_pid(),
        }
    }

    fn is_host(&self, uid: u32) -> io::Result<bool> {
        match self {
            Self::Pinned(process) => Ok(process.uid()? == uid && is_host(process)?),
            #[cfg(target_os = "macos")]
            Self::Foreign(_) => Ok(false),
        }
    }
}

/// What a peer this process started itself is.
#[cfg(feature = "peer-scope")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnChildren {
    /// Hosted, as whatever the daemon starts is.
    Hosted,
    /// Whatever this process is, as a window's browser host.
    AsSelf,
}

/// Whether the peer of `socket` runs inside a session cagents hosts.
///
/// # Errors
///
/// Fails when the kernel's evidence is unavailable, changes meanwhile or
/// names another user, which proves neither: a caller that guards something
/// must refuse the peer.
#[cfg(feature = "peer-scope")]
pub fn is_hosted(
    socket: &UnixStream,
    peer: PeerCredentials,
    own_children: OwnChildren,
) -> io::Result<bool> {
    if peer.uid != current_uid() || peer.pid <= 1 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    #[cfg(target_os = "linux")]
    own_pid_namespace()?;
    let process = PinnedProcess::socket_peer(socket, peer.pid)?;
    if process.exited()? {
        return Err(io::ErrorKind::NotFound.into());
    }
    // The daemon asks itself too, and nobody hosts it: its supervisor, which is
    // the parent of one that was started again, only looks like a host.
    if peer.pid == std::process::id() {
        return Ok(false);
    }
    descends_from_host(process, own_children)
}

/// Whether this process itself runs inside a session cagents hosts.
///
/// # Errors
///
/// As [`is_hosted`].
#[cfg(feature = "peer-scope")]
pub fn is_self_hosted() -> io::Result<bool> {
    #[cfg(target_os = "linux")]
    own_pid_namespace()?;
    descends_from_host(
        PinnedProcess::open(std::process::id())?,
        OwnChildren::Hosted,
    )
}

/// Refuses a `/proc` that numbers processes otherwise than the kernel numbers
/// them for this process.
#[cfg(all(target_os = "linux", feature = "peer-scope"))]
#[doc(hidden)]
pub fn own_pid_namespace() -> io::Result<()> {
    if fs::read_link("/proc/self")? != Path::new(&std::process::id().to_string()) {
        return Err(io::Error::other(
            "procfs is not in this process's PID namespace",
        ));
    }
    Ok(())
}

#[cfg(feature = "peer-scope")]
fn descends_from_host(process: PinnedProcess, own_children: OwnChildren) -> io::Result<bool> {
    #[cfg(target_os = "linux")]
    if in_session_scope(process.pid())? {
        return Ok(true);
    }
    let uid = current_uid();
    let mut process = Ancestor::Pinned(process);
    for _ in 0..MAX_ANCESTORS {
        let parent = process.parent_pid()?;
        if parent == std::process::id() && own_children == OwnChildren::Hosted {
            return Ok(true);
        }
        if parent == 1 {
            return Ok(false);
        }
        // A peer with invisible ancestry cannot prove that it is external.
        let ancestor = Ancestor::open(parent, uid)?;
        if process.parent_pid()? != parent {
            return Err(io::Error::other("the peer's ancestry changed"));
        }
        if ancestor.is_host(uid)? {
            return Ok(true);
        }
        process = ancestor;
    }
    Err(io::Error::other("the peer's ancestry is too deep"))
}

/// Whether `process` runs as a daemon or as a holder of one of its sessions.
///
/// # Errors
///
/// Fails when the process has exited or can't be read.
#[cfg(feature = "peer-scope")]
pub fn is_host(process: &PinnedProcess) -> io::Result<bool> {
    // The ancestor can be a retained holder launched by an earlier daemon.
    // A normal login ancestor such as sshd can deny executable lookup, so
    // also recognize the dedicated daemon and holder kernel process names.
    match process.executable() {
        Ok(path) if daemon_executable(&path) => return Ok(true),
        Ok(_) => {}
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::PermissionDenied | io::ErrorKind::NotFound
            ) => {}
        Err(error) => return Err(error),
    }
    Ok(matches!(
        process.command_name()?.as_slice(),
        b"cagentsd" | b"cagents-holder" | b"cagents-native"
    ))
}

/// Whether `unit` is a systemd scope a hosted session runs in.
#[cfg(all(target_os = "linux", feature = "peer-scope"))]
#[doc(hidden)]
pub fn is_session_scope(unit: &str) -> bool {
    unit.starts_with("cagents-session-") && unit.ends_with(".scope")
}

/// The session scope a membership path belongs to: the scope itself, or a
/// leaf a provider scope was divided into.
#[cfg(all(target_os = "linux", feature = "peer-scope"))]
#[doc(hidden)]
pub fn session_scope(membership: &str) -> Option<&str> {
    let (parent, leaf) = membership.rsplit_once('/')?;
    let scope = if leaf == "provider" || leaf.starts_with("command-") {
        parent
    } else {
        membership
    };
    scope
        .rsplit('/')
        .next()
        .is_some_and(is_session_scope)
        .then_some(scope)
}

/// Whether process `pid` is in a hosted session's scope, which a process that
/// left its session's tree still is.
///
/// # Errors
///
/// Fails when the process's membership can't be read.
#[cfg(all(target_os = "linux", feature = "peer-scope"))]
pub fn in_session_scope(pid: u32) -> io::Result<bool> {
    Ok(fs::read_to_string(format!("/proc/{pid}/cgroup"))?
        .lines()
        .filter_map(|line| line.strip_prefix("0::"))
        .any(|membership| session_scope(membership).is_some()))
}

#[cfg(all(test, target_os = "linux", feature = "peer-scope"))]
mod tests {
    use std::{
        io::Read,
        os::unix::{net::UnixListener, process::CommandExt},
        process::{Command, Stdio},
    };

    use super::*;
    use crate::pinned_process::peer_credentials;

    /// A child this process started connects to it, and is hosted only where
    /// this process's children are.
    #[test]
    fn whoever_asks_says_what_its_own_children_are() {
        const SOCKET: &str = "CAGENTS_TEST_HOSTED_PEER_SOCKET";
        if let Some(path) = std::env::var_os(SOCKET) {
            let mut socket = UnixStream::connect(path).unwrap();
            let _ = socket.read(&mut [0]);
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("socket");
        let listener = UnixListener::bind(&path).unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "hosted_peer::tests::whoever_asks_says_what_its_own_children_are",
            ])
            .env(SOCKET, &path)
            .stdout(Stdio::null())
            .process_group(0)
            .spawn()
            .unwrap();
        let (socket, _) = listener.accept().unwrap();
        let peer = peer_credentials(&socket).unwrap();
        let hosted = is_hosted(&socket, peer, OwnChildren::Hosted);
        let as_self = is_hosted(&socket, peer, OwnChildren::AsSelf);
        drop(socket);
        child.wait().unwrap();
        assert!(hosted.unwrap());
        assert_eq!(as_self.unwrap(), is_self_hosted().unwrap());
    }

    #[test]
    fn another_users_peer_proves_nothing() {
        let (socket, _other) = UnixStream::pair().unwrap();
        let peer = PeerCredentials {
            uid: current_uid().wrapping_add(1),
            pid: std::process::id(),
        };
        assert_eq!(
            is_hosted(&socket, peer, OwnChildren::AsSelf)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
    }
}
