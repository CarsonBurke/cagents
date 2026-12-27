//! The scope a local socket peer must use when requesting a daemon action.

#[cfg(target_os = "linux")]
use std::{fs, path::Path};
use std::{io, os::unix::net::UnixStream};

use cagents::daemon::{
    PeerCredentials, PinnedProcess, current_uid,
    holder_registry::Process,
    hosting::{MAX_ANCESTORS, daemon_executable},
};

/// Whether the local socket peer must present a session credential before
/// using user-scoped requests. Unavailable or changing kernel evidence
/// cannot grant user scope. Ancestry can only restrict a peer.
pub fn peer_requires_session_authority(socket: &UnixStream, peer: PeerCredentials) -> bool {
    !matches!(hosted_peer(socket, peer), Ok(false))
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

enum Ancestor {
    Pinned(PinnedProcess),
    #[cfg(target_os = "macos")]
    Foreign(cagents::pinned_process::ForeignAncestor),
}

impl Ancestor {
    fn open(
        pid: u32,
        #[cfg_attr(target_os = "linux", allow(unused_variables))] uid: u32,
    ) -> io::Result<Self> {
        match PinnedProcess::open(pid) {
            Ok(process) => Ok(Self::Pinned(process)),
            #[cfg(target_os = "macos")]
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                cagents::pinned_process::ForeignAncestor::open(pid, uid).map(Self::Foreign)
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

fn hosted_peer(socket: &UnixStream, peer: PeerCredentials) -> io::Result<bool> {
    let uid = current_uid();
    if peer.uid != uid || peer.pid <= 1 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    #[cfg(target_os = "linux")]
    if fs::read_link("/proc/self")? != Path::new(&std::process::id().to_string()) {
        return Err(io::Error::other(
            "procfs is not in the daemon's PID namespace",
        ));
    }
    let process = PinnedProcess::socket_peer(socket, peer.pid)?;
    if process.exited()? {
        return Err(io::ErrorKind::NotFound.into());
    }
    // The daemon asks itself too, and nobody hosts it: its supervisor, which is
    // the parent of one that was started again, only looks like a host.
    if peer.pid == std::process::id() {
        return Ok(false);
    }
    #[cfg(target_os = "linux")]
    if super::process_scope::in_session_scope(peer.pid)? {
        return Ok(true);
    }

    let mut process = Ancestor::Pinned(process);
    for _ in 0..MAX_ANCESTORS {
        let parent = process.parent_pid()?;
        if parent == std::process::id() {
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
    if fs::read_link("/proc/self")? != Path::new(&std::process::id().to_string()) {
        return Err(io::Error::other(
            "procfs is not in the daemon's PID namespace",
        ));
    }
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
            let (host, _) = identify(&ancestor)?;
            return Ok(HostedAncestry { processes, host });
        }
        process = ancestor;
    }
    Err(io::Error::other("the peer's ancestry is too deep"))
}

/// Whether `process` runs as a daemon or as a holder of one of its sessions.
pub(super) fn is_host(process: &PinnedProcess) -> io::Result<bool> {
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
