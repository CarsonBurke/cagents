//! The scope a local socket peer must use when requesting a daemon action.

use std::{io, os::unix::net::UnixStream};

#[cfg(target_os = "linux")]
use cagents::{
    daemon::current_uid,
    hosted_peer::{MAX_ANCESTORS, is_host, own_pid_namespace},
};
use cagents::{
    daemon::{PeerCredentials, PinnedProcess, holder_registry::Process},
    hosted_peer::{OwnChildren, is_hosted},
};

/// Whether the local socket peer must present a session credential before
/// using user-scoped requests. Unavailable or changing kernel evidence
/// cannot grant user scope. Ancestry can only restrict a peer.
pub fn peer_requires_session_authority(socket: &UnixStream, peer: PeerCredentials) -> bool {
    !matches!(is_hosted(socket, peer, OwnChildren::Hosted), Ok(false))
}

/// The local socket peer by its identity, read while it is pinned, so that a
/// process given its PID later cannot stand in for it.
///
/// # Errors
///
/// Returns `NotFound` when the peer has exited, and the underlying error when
/// it cannot be pinned or read.
pub fn peer_process(socket: &UnixStream, peer: PeerCredentials) -> io::Result<Process> {
    let process = PinnedProcess::socket_peer(socket, peer.pid)?;
    let identity = Process::read(process.pid() as i32)?;
    if process.exited()? {
        return Err(io::ErrorKind::NotFound.into());
    }
    Ok(identity)
}

/// A hosted socket peer's processes, from the peer up to the cagents
/// process that hosts them.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostedAncestry {
    /// The peer, then each of its ancestors in turn, ending with the one
    /// whose parent is [`Self::host`]: a terminal's first process, when the
    /// peer runs inside a terminal without having left its process tree.
    pub processes: Vec<Process>,
    /// The holder or daemon process the last of [`Self::processes`] is a
    /// child of.
    pub host: Process,
    /// Whether [`Self::host`] holds a terminal. This daemon and the helper of
    /// a chat hold none.
    pub in_terminal: bool,
}

/// The processes from a hosted socket peer up to the cagents holder or daemon
/// that hosts it, each read while pinned, so that a process that ends and
/// whose PID is reused meanwhile cannot stand in for it.
///
/// A process whose ancestry reaches init without passing a host process has
/// left the tree a host started, as a daemonized process does, and has no
/// hosted ancestry.
#[cfg(target_os = "linux")]
pub fn hosted_ancestry(socket: &UnixStream, peer: PeerCredentials) -> io::Result<HostedAncestry> {
    let uid = current_uid();
    if peer.uid != uid || peer.pid <= 1 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    own_pid_namespace()?;
    // The identity and parent are the pinned process's only while it has not
    // exited: until then its PID cannot name another process.
    let identify = |process: &PinnedProcess| -> io::Result<(Process, u32)> {
        let identity = Process::read(process.pid() as i32)?;
        let parent = process.parent_pid()?;
        if process.exited()? {
            return Err(io::ErrorKind::NotFound.into());
        }
        Ok((identity, parent))
    };
    let mut process = PinnedProcess::socket_peer(socket, peer.pid)?;
    let mut processes = Vec::new();
    for _ in 0..MAX_ANCESTORS {
        let (identity, parent) = identify(&process)?;
        processes.push(identity);
        if parent <= 1 {
            return Err(io::Error::other("the peer left its host's process tree"));
        }
        let ancestor = PinnedProcess::open(parent)?;
        if process.parent_pid()? != parent {
            return Err(io::Error::other("the peer's ancestry changed"));
        }
        if parent == std::process::id() || (ancestor.uid()? == uid && is_host(&ancestor)?) {
            let in_terminal =
                parent != std::process::id() && ancestor.command_name()? != b"cagents-native";
            let (host, _) = identify(&ancestor)?;
            return Ok(HostedAncestry {
                processes,
                host,
                in_terminal,
            });
        }
        process = ancestor;
    }
    Err(io::Error::other("the peer's ancestry is too deep"))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn a_socket_peer_is_named_as_a_holder_records_its_process() {
        let (_client, server) = UnixStream::pair().unwrap();
        let peer = cagents::daemon::peer_credentials(&server).unwrap();
        assert_eq!(
            peer_process(&server, peer).unwrap(),
            Process::read(std::process::id() as i32).unwrap()
        );
    }
}
