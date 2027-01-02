//! Fail-closed Linux peer confinement detection.
//!
//! When an agent session runs inside a provider sandbox (such as Codex
//! `workspace-write`, Claude `sandbox.enabled`, Muse, or Antigravity
//! `--sandbox`), the provider may escalate an individual command out of its
//! sandbox after the person approves it there. On Linux, comparing the kernel
//! confinement state of the socket's peer against the daemon's own unconfined
//! state lets cagents recognize an escalated command without prompting the
//! person a second time.
//!
//! Every uncertainty fails closed (`Confinement::Confined(_)`): non-Linux
//! platforms, kernels without `SO_PEERPIDFD`, vanished peers, unreadable
//! `/proc` entries, or a daemon that cannot itself rule out Landlock
//! (`NoNewPrivs != 0`, `Seccomp != 0`, or non-zero effective capabilities)
//! always report confined so cagents falls back to its own approval flow.

use std::os::unix::net::UnixStream;

use crate::pinned_process::PeerCredentials;

/// Whether the kernel proved a socket peer runs outside OS confinement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confinement {
    /// Kernel evidence proved the peer matches this daemon's unconfined state.
    Unconfined,
    /// The peer is confined, or confinement could not be ruled out.
    Confined(ConfinementReason),
}

impl Confinement {
    /// Returns `true` only when kernel evidence positively ruled out OS
    /// confinement.
    pub fn is_unconfined(self) -> bool {
        matches!(self, Self::Unconfined)
    }
}

/// Why [`socket_peer_confinement`] did not classify a peer as unconfined.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfinementReason {
    UnsupportedPlatform,
    NoPeerPidfd,
    InvalidPeer,
    ProcfsUnavailable,
    PeerExited,
    DaemonCannotRuleOutConfinement,
    NoNewPrivs,
    Seccomp,
    Capabilities,
    Credentials,
    Traced,
    NamespaceMismatch,
    RootMismatch,
    LsmMismatch,
    UnreadableEvidence,
}

/// Inspects the kernel confinement state of `stream`'s peer against this
/// daemon.
///
/// Always fails closed (`Confinement::Confined(_)`) on non-Linux platforms or
/// whenever confinement cannot be ruled out without TOCTOU races.
pub fn socket_peer_confinement(stream: &UnixStream, peer: PeerCredentials) -> Confinement {
    #[cfg(target_os = "linux")]
    {
        linux::socket_peer_confinement(stream, peer)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (stream, peer);
        Confinement::Confined(ConfinementReason::UnsupportedPlatform)
    }
}

#[cfg(any(target_os = "linux", test))]
mod model {
    use std::collections::BTreeMap;

    use super::{Confinement, ConfinementReason};

    pub(super) const CORE_NAMESPACES: [&str; 6] = ["user", "mnt", "net", "pid", "ipc", "uts"];

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) struct StatusSnapshot {
        pub uid: [u32; 4],
        pub gid: [u32; 4],
        pub no_new_privs: u8,
        pub seccomp: u8,
        pub seccomp_filters: Option<u32>,
        pub cap_eff: u64,
        pub cap_prm: u64,
        pub cap_bnd: u64,
        pub tracer_pid: u32,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) enum LsmLabel {
        Absent,
        Present(Vec<u8>),
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) struct ProcessSnapshot {
        pub status: StatusSnapshot,
        pub namespaces: BTreeMap<String, (u64, u64)>,
        pub root: (u64, u64),
        pub lsm: [LsmLabel; 3],
    }

    fn single_field<'a>(text: &'a str, key: &str) -> Option<&'a str> {
        let mut matches = text.lines().filter_map(|line| line.strip_prefix(key));
        let value = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        Some(value.trim())
    }

    fn optional_single_field<'a>(text: &'a str, key: &str) -> Option<Option<&'a str>> {
        let mut matches = text.lines().filter_map(|line| line.strip_prefix(key));
        let Some(value) = matches.next() else {
            return Some(None);
        };
        if matches.next().is_some() {
            return None;
        }
        Some(Some(value.trim()))
    }

    fn parse_quad_u32(value: &str) -> Option<[u32; 4]> {
        let mut parts = value.split_whitespace();
        let quad = [
            parts.next()?.parse::<u32>().ok()?,
            parts.next()?.parse::<u32>().ok()?,
            parts.next()?.parse::<u32>().ok()?,
            parts.next()?.parse::<u32>().ok()?,
        ];
        if parts.next().is_some() {
            return None;
        }
        Some(quad)
    }

    fn parse_hex_u64(value: &str) -> Option<u64> {
        if value.is_empty() || value.len() > 16 {
            return None;
        }
        u64::from_str_radix(value, 16).ok()
    }

    pub(super) fn parse_status(text: &str) -> Option<StatusSnapshot> {
        let uid = parse_quad_u32(single_field(text, "Uid:")?)?;
        let gid = parse_quad_u32(single_field(text, "Gid:")?)?;
        let no_new_privs = single_field(text, "NoNewPrivs:")?.parse::<u8>().ok()?;
        let seccomp = single_field(text, "Seccomp:")?.parse::<u8>().ok()?;
        let seccomp_filters = match optional_single_field(text, "Seccomp_filters:")? {
            Some(raw) => Some(raw.parse::<u32>().ok()?),
            None => None,
        };
        let cap_eff = parse_hex_u64(single_field(text, "CapEff:")?)?;
        let cap_prm = parse_hex_u64(single_field(text, "CapPrm:")?)?;
        let cap_bnd = parse_hex_u64(single_field(text, "CapBnd:")?)?;
        let tracer_pid = single_field(text, "TracerPid:")?.parse::<u32>().ok()?;
        Some(StatusSnapshot {
            uid,
            gid,
            no_new_privs,
            seccomp,
            seccomp_filters,
            cap_eff,
            cap_prm,
            cap_bnd,
            tracer_pid,
        })
    }

    pub(super) fn parse_single_nspid(text: &str) -> Option<Vec<u32>> {
        let raw = single_field(text, "NSpid:")?;
        let pids: Vec<u32> = raw
            .split_whitespace()
            .map(str::parse::<u32>)
            .collect::<Result<Vec<_>, _>>()
            .ok()?;
        if pids.is_empty() {
            return None;
        }
        Some(pids)
    }

    pub(super) fn parse_fdinfo_pid(text: &str) -> Option<u32> {
        single_field(text, "Pid:")?.parse::<u32>().ok()
    }

    pub(super) fn evaluate_confinement(
        daemon: &ProcessSnapshot,
        peer: &ProcessSnapshot,
    ) -> Confinement {
        // Linux exposes no Landlock status field in /proc/<pid>/status; ruling
        // out unprivileged Landlock relies on `NoNewPrivs == 0` and ruling out
        // privileged Landlock relies on `CapEff == 0` and `CapPrm == 0`. If the
        // daemon itself already has any of these set, or runs as root, it
        // cannot rule out confinement on its peers.
        if daemon.status.no_new_privs != 0
            || daemon.status.seccomp != 0
            || daemon
                .status
                .seccomp_filters
                .is_some_and(|count| count != 0)
            || daemon.status.cap_eff != 0
            || daemon.status.cap_prm != 0
            || daemon.status.tracer_pid != 0
            || daemon.status.uid.contains(&0)
        {
            return Confinement::Confined(ConfinementReason::DaemonCannotRuleOutConfinement);
        }

        for required in CORE_NAMESPACES {
            if !daemon.namespaces.contains_key(required) {
                return Confinement::Confined(ConfinementReason::NamespaceMismatch);
            }
        }

        if peer.status.uid != daemon.status.uid
            || peer.status.gid != daemon.status.gid
            || peer.status.uid.contains(&0)
        {
            return Confinement::Confined(ConfinementReason::Credentials);
        }

        if peer.status.no_new_privs != 0 {
            return Confinement::Confined(ConfinementReason::NoNewPrivs);
        }

        if peer.status.seccomp != 0 || peer.status.seccomp_filters != daemon.status.seccomp_filters
        {
            return Confinement::Confined(ConfinementReason::Seccomp);
        }

        if peer.status.tracer_pid != 0 {
            return Confinement::Confined(ConfinementReason::Traced);
        }

        if peer.status.cap_eff != 0
            || peer.status.cap_prm != 0
            || peer.status.cap_bnd != daemon.status.cap_bnd
        {
            return Confinement::Confined(ConfinementReason::Capabilities);
        }

        for (name, daemon_ns) in &daemon.namespaces {
            if peer.namespaces.get(name) != Some(daemon_ns) {
                return Confinement::Confined(ConfinementReason::NamespaceMismatch);
            }
        }

        if peer.root != daemon.root {
            return Confinement::Confined(ConfinementReason::RootMismatch);
        }

        if peer.lsm != daemon.lsm {
            return Confinement::Confined(ConfinementReason::LsmMismatch);
        }

        Confinement::Unconfined
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::{
        collections::BTreeMap,
        ffi::{CStr, CString},
        fs::File,
        io::{self, Read},
        os::{
            fd::{AsRawFd, FromRawFd, OwnedFd},
            unix::net::UnixStream,
        },
        sync::OnceLock,
    };

    use super::{
        Confinement, ConfinementReason,
        model::{
            LsmLabel, ProcessSnapshot, evaluate_confinement, parse_fdinfo_pid, parse_single_nspid,
            parse_status,
        },
    };
    use crate::pinned_process::PeerCredentials;

    const MAX_PROC_TEXT_BYTES: usize = 128 * 1024;
    const MAX_LSM_BYTES: usize = 4096;
    const LSM_PATHS: [&str; 3] = [
        "attr/current",
        "attr/apparmor/current",
        "attr/smack/current",
    ];

    /// The daemon's own `/proc/self/*` confinement evidence, captured once per
    /// PID. Because Linux confinement is monotonic and the daemon never mutates
    /// its own credentials, namespaces, root, seccomp, capabilities, or LSM
    /// label after startup, reusing this snapshot eliminates ~25 `/proc/self/*`
    /// syscalls per hosted peer connection.
    struct DaemonEvidence {
        pid: u32,
        ns_names: Vec<String>,
        snapshot: ProcessSnapshot,
    }

    static DAEMON_EVIDENCE: OnceLock<DaemonEvidence> = OnceLock::new();

    fn read_daemon_evidence(
        procfs: &Procfs,
        own_pid: u32,
    ) -> Result<DaemonEvidence, ConfinementReason> {
        let own_status_text = procfs
            .read_text("self/status", MAX_PROC_TEXT_BYTES)
            .map_err(|_| ConfinementReason::UnreadableEvidence)?;
        if parse_single_nspid(&own_status_text).as_deref() != Some(&[own_pid]) {
            return Err(ConfinementReason::ProcfsUnavailable);
        }
        let ns_names = procfs
            .list_namespace_names()
            .map_err(|_| ConfinementReason::UnreadableEvidence)?;
        let snapshot = procfs.snapshot("self", Some(&own_status_text), &ns_names)?;
        Ok(DaemonEvidence {
            pid: own_pid,
            ns_names,
            snapshot,
        })
    }

    pub(super) fn socket_peer_confinement(
        stream: &UnixStream,
        peer: PeerCredentials,
    ) -> Confinement {
        let own_uid = crate::user_runtime::current_uid();
        if peer.pid <= 1 || peer.uid == 0 || peer.uid != own_uid || i32::try_from(peer.pid).is_err()
        {
            return Confinement::Confined(ConfinementReason::InvalidPeer);
        }

        // Require SO_PEERPIDFD (no pidfd_open fallback): the kernel binds
        // sk->sk_peer_pid at connect(2), eliminating PID-reuse races before
        // inspection begins. Note that SO_PEERPIDFD returns a thread-group
        // (PIDTYPE_TGID) pidfd and `/proc/<tgid>/*` inspects the thread-group
        // leader; because Linux confinement is monotonic and inherited across
        // fork/clone/execve, a confined process cannot produce an unconfined
        // thread-group leader.
        let pidfd = match peer_pidfd(stream) {
            Ok(fd) => fd,
            Err(_) => return Confinement::Confined(ConfinementReason::NoPeerPidfd),
        };

        if !pidfd_alive(&pidfd) {
            return Confinement::Confined(ConfinementReason::PeerExited);
        }

        let procfs = match Procfs::open() {
            Ok(procfs) => procfs,
            Err(_) => return Confinement::Confined(ConfinementReason::ProcfsUnavailable),
        };

        let own_pid = std::process::id();
        let uncached;
        let daemon = match DAEMON_EVIDENCE.get() {
            Some(cached) if cached.pid == own_pid => cached,
            _ => match read_daemon_evidence(&procfs, own_pid) {
                Ok(fresh) => match DAEMON_EVIDENCE.set(fresh) {
                    Ok(()) => DAEMON_EVIDENCE.get().expect("daemon evidence just set"),
                    Err(fresh) => match DAEMON_EVIDENCE.get() {
                        Some(cached) if cached.pid == own_pid => cached,
                        _ => {
                            uncached = fresh;
                            &uncached
                        }
                    },
                },
                Err(reason) => return Confinement::Confined(reason),
            },
        };

        let fdinfo_path = format!("self/fdinfo/{}", pidfd.as_raw_fd());
        let fdinfo_text = match procfs.read_text(&fdinfo_path, MAX_PROC_TEXT_BYTES) {
            Ok(text) => text,
            Err(_) => return Confinement::Confined(ConfinementReason::UnreadableEvidence),
        };
        if parse_fdinfo_pid(&fdinfo_text) != Some(peer.pid)
            || parse_single_nspid(&fdinfo_text).as_deref() != Some(&[peer.pid])
        {
            return Confinement::Confined(ConfinementReason::NamespaceMismatch);
        }

        let peer_prefix = peer.pid.to_string();
        let peer_snapshot = match procfs.snapshot(&peer_prefix, None, &daemon.ns_names) {
            Ok(snapshot) => snapshot,
            Err(reason) => return Confinement::Confined(reason),
        };

        // Post-read liveness proof: because the peer remained alive from
        // connect(2) through all /proc reads, its PID could not have been
        // recycled, and none of the checked confinement states can be relaxed
        // by an unprivileged process.
        if !pidfd_alive(&pidfd) {
            return Confinement::Confined(ConfinementReason::PeerExited);
        }

        evaluate_confinement(&daemon.snapshot, &peer_snapshot)
    }

    fn peer_pidfd(stream: &UnixStream) -> io::Result<OwnedFd> {
        let mut fd: libc::c_int = -1;
        let mut size = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: fd and size describe a live c_int buffer; a successful
        // SO_PEERPIDFD returns a fresh descriptor owned by this process.
        let result = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERPIDFD,
                (&raw mut fd).cast(),
                &mut size,
            )
        };
        if result != 0 {
            return Err(io::Error::last_os_error());
        }
        if size as usize != std::mem::size_of::<libc::c_int>() || fd < 0 {
            return Err(io::Error::other("invalid SO_PEERPIDFD result"));
        }
        // SAFETY: getsockopt succeeded and transferred ownership of fd.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    fn pidfd_alive(pidfd: &OwnedFd) -> bool {
        let mut pollfd = libc::pollfd {
            fd: pidfd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        loop {
            // SAFETY: pidfd is live and pollfd points to one initialized entry.
            let ready = unsafe { libc::poll(&raw mut pollfd, 1, 0) };
            if ready == 0 {
                return true;
            }
            if ready < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return false;
        }
    }

    struct Procfs(OwnedFd);

    impl Procfs {
        fn open() -> io::Result<Self> {
            let path = CString::new("/proc").expect("static procfs path");
            // SAFETY: NUL-terminated static path opened with O_PATH | O_DIRECTORY | O_CLOEXEC.
            let fd = unsafe {
                libc::open(
                    path.as_ptr(),
                    libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: open succeeded and returned a new descriptor.
            let fd = unsafe { OwnedFd::from_raw_fd(fd) };
            let mut statfs = std::mem::MaybeUninit::<libc::statfs>::uninit();
            // SAFETY: fd is live and statfs points to writable memory of exact size.
            if unsafe { libc::fstatfs(fd.as_raw_fd(), statfs.as_mut_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: fstatfs initialized statfs.
            if unsafe { statfs.assume_init() }.f_type != libc::PROC_SUPER_MAGIC {
                return Err(io::Error::other("/proc is not procfs"));
            }
            Ok(Self(fd))
        }

        fn open_beneath(&self, entry: &str, flags: libc::c_int) -> io::Result<OwnedFd> {
            #[repr(C)]
            struct OpenHow {
                flags: u64,
                mode: u64,
                resolve: u64,
            }
            let how = OpenHow {
                flags: u64::from(flags as libc::c_uint),
                mode: 0,
                resolve: libc::RESOLVE_BENEATH
                    | libc::RESOLVE_NO_XDEV
                    | libc::RESOLVE_NO_MAGICLINKS,
            };
            let entry = CString::new(entry).map_err(io::Error::other)?;
            // SAFETY: dirfd, NUL-terminated path, and OpenHow remain live for the syscall.
            let fd = unsafe {
                libc::syscall(
                    libc::SYS_openat2,
                    self.0.as_raw_fd(),
                    entry.as_ptr(),
                    &raw const how,
                    std::mem::size_of::<OpenHow>(),
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: openat2 succeeded and returned a fresh owned descriptor.
            Ok(unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) })
        }

        fn read_bytes(&self, entry: &str, max_bytes: usize) -> io::Result<Vec<u8>> {
            let fd = self.open_beneath(entry, libc::O_RDONLY | libc::O_CLOEXEC)?;
            let file = File::from(fd);
            let mut buf = Vec::new();
            file.take((max_bytes + 1) as u64).read_to_end(&mut buf)?;
            if buf.len() > max_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "procfs file exceeded size limit",
                ));
            }
            Ok(buf)
        }

        fn read_text(&self, entry: &str, max_bytes: usize) -> io::Result<String> {
            let bytes = self.read_bytes(entry, max_bytes)?;
            String::from_utf8(bytes).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "procfs file was not UTF-8")
            })
        }

        fn list_namespace_names(&self) -> io::Result<Vec<String>> {
            let dir_fd = self.open_beneath(
                "self/ns",
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )?;
            let raw_fd = dir_fd.as_raw_fd();
            // SAFETY: fdopendir takes ownership of dir_fd on success.
            let dir = unsafe { libc::fdopendir(raw_fd) };
            if dir.is_null() {
                return Err(io::Error::last_os_error());
            }
            // Ownership transferred to `dir`; prevent double close.
            std::mem::forget(dir_fd);

            struct DirGuard(*mut libc::DIR);
            impl Drop for DirGuard {
                fn drop(&mut self) {
                    // SAFETY: self.0 is an open DIR* owned exclusively by this guard.
                    unsafe {
                        libc::closedir(self.0);
                    }
                }
            }
            let _guard = DirGuard(dir);

            let mut names = Vec::new();
            loop {
                // SAFETY: clearing errno before readdir distinguishes EOF from error.
                unsafe {
                    *libc::__errno_location() = 0;
                }
                // SAFETY: dir is a valid open DIR* handle.
                let entry = unsafe { libc::readdir(dir) };
                if entry.is_null() {
                    let err = io::Error::last_os_error();
                    if err.raw_os_error() != Some(0) {
                        return Err(err);
                    }
                    break;
                }
                // SAFETY: d_name is a NUL-terminated C string inside the dirent.
                let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
                let Ok(name) = name.to_str() else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "non-UTF-8 namespace name",
                    ));
                };
                if name == "." || name == ".." {
                    continue;
                }
                if name.is_empty() || name.contains('/') {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid namespace name",
                    ));
                }
                names.push(name.to_owned());
            }
            Ok(names)
        }

        fn stat_magic_link(&self, entry: &str) -> io::Result<(u64, u64)> {
            let entry = CString::new(entry).map_err(io::Error::other)?;
            let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
            // SAFETY: proc_fd is a verified PROC_SUPER_MAGIC descriptor, entry
            // is NUL-terminated, and flags=0 follows the procfs magic link.
            if unsafe { libc::fstatat(self.0.as_raw_fd(), entry.as_ptr(), st.as_mut_ptr(), 0) } != 0
            {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: fstatat initialized st.
            let st = unsafe { st.assume_init() };
            Ok((st.st_dev, st.st_ino))
        }

        fn read_lsm(&self, prefix: &str, rel: &str) -> Result<LsmLabel, ConfinementReason> {
            let path = format!("{prefix}/{rel}");
            match self.read_bytes(&path, MAX_LSM_BYTES) {
                Ok(bytes) => Ok(LsmLabel::Present(bytes)),
                Err(error) if matches!(error.raw_os_error(), Some(libc::ENOENT | libc::EINVAL)) => {
                    Ok(LsmLabel::Absent)
                }
                Err(_) => Err(ConfinementReason::UnreadableEvidence),
            }
        }

        fn snapshot(
            &self,
            prefix: &str,
            cached_status: Option<&str>,
            ns_names: &[String],
        ) -> Result<ProcessSnapshot, ConfinementReason> {
            let owned_status;
            let status_text = match cached_status {
                Some(text) => text,
                None => {
                    owned_status = self
                        .read_text(&format!("{prefix}/status"), MAX_PROC_TEXT_BYTES)
                        .map_err(|_| ConfinementReason::UnreadableEvidence)?;
                    &owned_status
                }
            };
            let status = parse_status(status_text).ok_or(ConfinementReason::UnreadableEvidence)?;

            let mut namespaces = BTreeMap::new();
            for name in ns_names {
                let id = self
                    .stat_magic_link(&format!("{prefix}/ns/{name}"))
                    .map_err(|_| ConfinementReason::UnreadableEvidence)?;
                namespaces.insert(name.clone(), id);
            }

            let root = self
                .stat_magic_link(&format!("{prefix}/root"))
                .map_err(|_| ConfinementReason::UnreadableEvidence)?;

            let lsm = [
                self.read_lsm(prefix, LSM_PATHS[0])?,
                self.read_lsm(prefix, LSM_PATHS[1])?,
                self.read_lsm(prefix, LSM_PATHS[2])?,
            ];

            Ok(ProcessSnapshot {
                status,
                namespaces,
                root,
                lsm,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{
        Confinement, ConfinementReason,
        model::{
            CORE_NAMESPACES, LsmLabel, ProcessSnapshot, StatusSnapshot, evaluate_confinement,
            parse_fdinfo_pid, parse_single_nspid, parse_status,
        },
    };

    fn sample_status_text() -> &'static str {
        "\
Name:\tcagents
Umask:\t0022
State:\tS (sleeping)
Pid:\t4242
TracerPid:\t0
NSpid:\t4242
Uid:\t1000\t1000\t1000\t1000
Gid:\t1000\t1000\t1000\t1000
CapInh:\t0000000000000000
CapPrm:\t0000000000000000
CapEff:\t0000000000000000
CapBnd:\t000001ffffffffff
CapAmb:\t0000000000000000
NoNewPrivs:\t0
Seccomp:\t0
Seccomp_filters:\t0
"
    }

    fn base_snapshot() -> ProcessSnapshot {
        let mut namespaces = BTreeMap::new();
        for (i, name) in CORE_NAMESPACES
            .iter()
            .chain(["cgroup", "time"].iter())
            .enumerate()
        {
            namespaces.insert((*name).to_owned(), (4, 4_026_531_840 + i as u64));
        }
        ProcessSnapshot {
            status: StatusSnapshot {
                uid: [1000, 1000, 1000, 1000],
                gid: [1000, 1000, 1000, 1000],
                no_new_privs: 0,
                seccomp: 0,
                seccomp_filters: Some(0),
                cap_eff: 0,
                cap_prm: 0,
                cap_bnd: 0x0000_01ff_ffff_ffff,
                tracer_pid: 0,
            },
            namespaces,
            root: (2049, 2),
            lsm: [
                LsmLabel::Present(b"unconfined\n".to_vec()),
                LsmLabel::Present(b"unconfined\n".to_vec()),
                LsmLabel::Absent,
            ],
        }
    }

    #[test]
    fn parse_status_valid_and_rejects_missing_or_duplicate_fields() {
        let parsed = parse_status(sample_status_text()).expect("valid status");
        assert_eq!(parsed.uid, [1000; 4]);
        assert_eq!(parsed.gid, [1000; 4]);
        assert_eq!(parsed.no_new_privs, 0);
        assert_eq!(parsed.seccomp, 0);
        assert_eq!(parsed.seccomp_filters, Some(0));
        assert_eq!(parsed.cap_eff, 0);
        assert_eq!(parsed.cap_prm, 0);
        assert_eq!(parsed.cap_bnd, 0x0000_01ff_ffff_ffff);

        // Missing Seccomp_filters is allowed (kernels < 5.9).
        let without_filters = sample_status_text().replace("Seccomp_filters:\t0\n", "");
        let parsed_old = parse_status(&without_filters).expect("kernel < 5.9 status");
        assert_eq!(parsed_old.seccomp_filters, None);

        // Missing required fields fail closed.
        for field in [
            "Uid:",
            "Gid:",
            "TracerPid:",
            "NoNewPrivs:",
            "Seccomp:",
            "CapEff:",
            "CapPrm:",
            "CapBnd:",
        ] {
            let stripped: String = sample_status_text()
                .lines()
                .filter(|line| !line.starts_with(field))
                .map(|line| format!("{line}\n"))
                .collect();
            assert!(
                parse_status(&stripped).is_none(),
                "missing {field} must fail closed"
            );
        }

        // Duplicate fields fail closed.
        let duplicated = format!("{}NoNewPrivs:\t0\n", sample_status_text());
        assert!(parse_status(&duplicated).is_none());

        assert_eq!(parse_single_nspid(sample_status_text()), Some(vec![4242]));
        assert_eq!(
            parse_fdinfo_pid("pos:\t0\nPid:\t99\nNSpid:\t99\n"),
            Some(99)
        );
    }

    #[test]
    fn evaluate_confinement_matrix() {
        let daemon = base_snapshot();
        let peer = base_snapshot();
        assert_eq!(
            evaluate_confinement(&daemon, &peer),
            Confinement::Unconfined
        );

        // Peer NoNewPrivs=1 (covers unprivileged Landlock and seccomp).
        let mut confined = base_snapshot();
        confined.status.no_new_privs = 1;
        assert_eq!(
            evaluate_confinement(&daemon, &confined),
            Confinement::Confined(ConfinementReason::NoNewPrivs)
        );

        // CRITICAL: Daemon NoNewPrivs=1 cannot rule out peer Landlock even if both are 1.
        let mut hardened_daemon = base_snapshot();
        hardened_daemon.status.no_new_privs = 1;
        assert_eq!(
            evaluate_confinement(&hardened_daemon, &confined),
            Confinement::Confined(ConfinementReason::DaemonCannotRuleOutConfinement)
        );

        // Daemon with non-zero CapEff or root fails closed.
        let mut cap_daemon = base_snapshot();
        cap_daemon.status.cap_eff = 1;
        assert_eq!(
            evaluate_confinement(&cap_daemon, &peer),
            Confinement::Confined(ConfinementReason::DaemonCannotRuleOutConfinement)
        );
        let mut root_daemon = base_snapshot();
        root_daemon.status.uid = [0, 0, 0, 0];
        assert_eq!(
            evaluate_confinement(&root_daemon, &peer),
            Confinement::Confined(ConfinementReason::DaemonCannotRuleOutConfinement)
        );

        // Seccomp strict/filter or mismatched Seccomp_filters.
        for mode in [1, 2] {
            let mut seccomp_peer = base_snapshot();
            seccomp_peer.status.seccomp = mode;
            assert_eq!(
                evaluate_confinement(&daemon, &seccomp_peer),
                Confinement::Confined(ConfinementReason::Seccomp)
            );
        }
        let mut filters_peer = base_snapshot();
        filters_peer.status.seccomp_filters = Some(1);
        assert_eq!(
            evaluate_confinement(&daemon, &filters_peer),
            Confinement::Confined(ConfinementReason::Seccomp)
        );
        let mut old_daemon = base_snapshot();
        let mut old_peer = base_snapshot();
        old_daemon.status.seccomp_filters = None;
        old_peer.status.seccomp_filters = None;
        assert_eq!(
            evaluate_confinement(&old_daemon, &old_peer),
            Confinement::Unconfined
        );
        assert_eq!(
            evaluate_confinement(&daemon, &old_peer),
            Confinement::Confined(ConfinementReason::Seccomp)
        );

        // Traced peer or daemon (e.g. ptrace-based sandboxes) fails closed.
        let mut traced_peer = base_snapshot();
        traced_peer.status.tracer_pid = 9999;
        assert_eq!(
            evaluate_confinement(&daemon, &traced_peer),
            Confinement::Confined(ConfinementReason::Traced)
        );
        let mut traced_daemon = base_snapshot();
        traced_daemon.status.tracer_pid = 9999;
        assert_eq!(
            evaluate_confinement(&traced_daemon, &peer),
            Confinement::Confined(ConfinementReason::DaemonCannotRuleOutConfinement)
        );

        // Capability bounding set drop or non-zero effective/permitted capabilities.
        let mut cap_bnd_peer = base_snapshot();
        cap_bnd_peer.status.cap_bnd = 0;
        assert_eq!(
            evaluate_confinement(&daemon, &cap_bnd_peer),
            Confinement::Confined(ConfinementReason::Capabilities)
        );
        let mut cap_eff_peer = base_snapshot();
        cap_eff_peer.status.cap_eff = 1 << 21;
        assert_eq!(
            evaluate_confinement(&daemon, &cap_eff_peer),
            Confinement::Confined(ConfinementReason::Capabilities)
        );

        // Credential mismatch.
        let mut gid_peer = base_snapshot();
        gid_peer.status.gid[1] = 1001;
        assert_eq!(
            evaluate_confinement(&daemon, &gid_peer),
            Confinement::Confined(ConfinementReason::Credentials)
        );

        // Every namespace (core + extra) must match.
        for ns in CORE_NAMESPACES.iter().chain(["cgroup", "time"].iter()) {
            let mut ns_peer = base_snapshot();
            let entry = ns_peer.namespaces.get_mut(*ns).unwrap();
            entry.1 += 1;
            assert_eq!(
                evaluate_confinement(&daemon, &ns_peer),
                Confinement::Confined(ConfinementReason::NamespaceMismatch),
                "namespace {ns} mismatch must fail closed"
            );
            ns_peer.namespaces.remove(*ns);
            assert_eq!(
                evaluate_confinement(&daemon, &ns_peer),
                Confinement::Confined(ConfinementReason::NamespaceMismatch),
                "missing namespace {ns} must fail closed"
            );
        }

        // Missing core namespace on daemon fails closed.
        let mut missing_core = base_snapshot();
        missing_core.namespaces.remove("mnt");
        assert_eq!(
            evaluate_confinement(&missing_core, &peer),
            Confinement::Confined(ConfinementReason::NamespaceMismatch)
        );

        // chroot / root mismatch.
        let mut chroot_peer = base_snapshot();
        chroot_peer.root.1 += 1;
        assert_eq!(
            evaluate_confinement(&daemon, &chroot_peer),
            Confinement::Confined(ConfinementReason::RootMismatch)
        );

        // LSM label matching and mismatch.
        let mut no_lsm_daemon = base_snapshot();
        let mut no_lsm_peer = base_snapshot();
        no_lsm_daemon.lsm = [LsmLabel::Absent, LsmLabel::Absent, LsmLabel::Absent];
        no_lsm_peer.lsm = [LsmLabel::Absent, LsmLabel::Absent, LsmLabel::Absent];
        assert_eq!(
            evaluate_confinement(&no_lsm_daemon, &no_lsm_peer),
            Confinement::Unconfined
        );
        let mut apparmor_peer = base_snapshot();
        apparmor_peer.lsm[0] = LsmLabel::Present(b"codex-sandbox (enforce)\n".to_vec());
        assert_eq!(
            evaluate_confinement(&daemon, &apparmor_peer),
            Confinement::Confined(ConfinementReason::LsmMismatch)
        );
        let mut absent_lsm_peer = base_snapshot();
        absent_lsm_peer.lsm[0] = LsmLabel::Absent;
        assert_eq!(
            evaluate_confinement(&daemon, &absent_lsm_peer),
            Confinement::Confined(ConfinementReason::LsmMismatch)
        );
    }

    #[cfg(target_os = "linux")]
    mod linux_kernel_tests {
        use std::{
            io::{Read, Write},
            os::unix::{
                net::{UnixListener, UnixStream},
                process::CommandExt,
            },
            path::Path,
            process::{Child, Command, Stdio},
            time::Duration,
        };

        use super::super::{Confinement, ConfinementReason, socket_peer_confinement};
        use crate::pinned_process::peer_credentials;

        const CHILD_SOCKET_ENV: &str = "CAGENTS_TEST_CONFINEMENT_SOCKET";
        const CHILD_MODE_ENV: &str = "CAGENTS_TEST_CONFINEMENT_MODE";

        #[test]
        fn child_helper_connects_when_invoked() {
            let Ok(socket_path) = std::env::var(CHILD_SOCKET_ENV) else {
                return;
            };
            let mode = std::env::var(CHILD_MODE_ENV).unwrap_or_default();
            match mode.as_str() {
                "nondumpable" => {
                    // PR_SET_DUMPABLE is reset on execve, so set it in the
                    // exec'd child before connecting.
                    // SAFETY: prctl(PR_SET_DUMPABLE, 0, 0, 0, 0) has no pointer args.
                    let rc = unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) };
                    assert_eq!(rc, 0, "prctl(PR_SET_DUMPABLE, 0) failed");
                }
                "userns" => {
                    // SAFETY: unshare(CLONE_NEWUSER) takes no pointers.
                    let rc = unsafe { libc::unshare(libc::CLONE_NEWUSER) };
                    if rc != 0 {
                        // Some kernels / AppArmor policies disable unprivileged
                        // user namespaces; inform parent so the test skips only
                        // this subcase.
                        if let Ok(mut stream) = UnixStream::connect(socket_path) {
                            let _ = stream.write_all(b"skip!");
                        }
                        std::process::exit(0);
                    }
                }
                _ => {}
            }
            let mut stream = UnixStream::connect(socket_path).expect("connect to test socket");
            if mode == "exit_fast" {
                drop(stream);
                std::process::exit(0);
            }
            let _ = stream.write_all(b"ready");
            let mut byte = [0u8; 1];
            let _ = stream.read(&mut byte);
            std::process::exit(0);
        }

        fn spawn_helper(
            socket: &Path,
            mode: &str,
            pre_exec: impl FnMut() -> std::io::Result<()> + Send + Sync + 'static,
        ) -> Child {
            let exe = std::env::current_exe().expect("test binary path");
            let mut cmd = Command::new(exe);
            cmd.arg("--exact")
                .arg("peer_confinement::tests::linux_kernel_tests::child_helper_connects_when_invoked")
                .arg("--nocapture")
                .env(CHILD_SOCKET_ENV, socket)
                .env(CHILD_MODE_ENV, mode)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            // SAFETY: callers only invoke async-signal-safe prctl syscalls.
            unsafe {
                cmd.pre_exec(pre_exec);
            }
            cmd.spawn().expect("spawn confinement helper")
        }

        fn accept_tag(listener: &UnixListener) -> (UnixStream, [u8; 5]) {
            let (mut stream, _) = listener.accept().expect("accept helper");
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut buf = [0u8; 5];
            stream.read_exact(&mut buf).expect("read helper tag");
            (stream, buf)
        }

        #[test]
        fn real_linux_peer_confinement_detects_no_new_privs_dumpable_userns_and_exit_toctou() {
            let dir = tempfile::tempdir().expect("tempdir");
            let socket = dir.path().join("confinement.sock");
            let listener = UnixListener::bind(&socket).expect("bind socket");

            // 1. Unconfined sibling child: Unconfined when test runner is
            // unconfined, or DaemonCannotRuleOutConfinement inside a confined
            // test container (never flaky).
            let mut plain_child = spawn_helper(&socket, "plain", || Ok(()));
            let (mut plain_stream, tag) = accept_tag(&listener);
            assert_eq!(&tag, b"ready");
            let plain_peer = peer_credentials(&plain_stream).expect("peer creds");
            let plain_result = socket_peer_confinement(&plain_stream, plain_peer);
            // Second call hits the cached daemon `/proc/self/*` snapshot and
            // must produce the identical classification.
            assert_eq!(
                socket_peer_confinement(&plain_stream, plain_peer),
                plain_result
            );
            let _ = plain_stream.write_all(b"x");
            let _ = plain_child.wait();
            assert!(
                matches!(
                    plain_result,
                    Confinement::Unconfined
                        | Confinement::Confined(
                            ConfinementReason::DaemonCannotRuleOutConfinement
                                | ConfinementReason::NoPeerPidfd
                        )
                ),
                "unexpected plain child confinement result: {plain_result:?}"
            );

            // 2. Child with PR_SET_NO_NEW_PRIVS=1 (same signal Landlock and
            // unprivileged seccomp require) MUST always report Confined.
            let mut nnp_child = spawn_helper(&socket, "plain", || {
                // SAFETY: prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) is async-signal-safe.
                if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
            let (mut nnp_stream, tag) = accept_tag(&listener);
            assert_eq!(&tag, b"ready");
            let nnp_peer = peer_credentials(&nnp_stream).expect("peer creds");
            let nnp_result = socket_peer_confinement(&nnp_stream, nnp_peer);
            let _ = nnp_stream.write_all(b"x");
            let _ = nnp_child.wait();
            assert!(
                !nnp_result.is_unconfined(),
                "NoNewPrivs child must be confined"
            );
            if plain_result == Confinement::Unconfined {
                assert_eq!(
                    nnp_result,
                    Confinement::Confined(ConfinementReason::NoNewPrivs)
                );
            }

            // 3. Child with PR_SET_DUMPABLE=0 denies /proc/<pid>/ns/* reads
            // and MUST fail closed as Confined.
            let mut nodump_child = spawn_helper(&socket, "nondumpable", || Ok(()));
            let (mut nodump_stream, tag) = accept_tag(&listener);
            assert_eq!(&tag, b"ready");
            let nodump_peer = peer_credentials(&nodump_stream).expect("peer creds");
            let nodump_result = socket_peer_confinement(&nodump_stream, nodump_peer);
            let _ = nodump_stream.write_all(b"x");
            let _ = nodump_child.wait();
            assert!(
                !nodump_result.is_unconfined(),
                "non-dumpable child must fail closed"
            );
            if plain_result == Confinement::Unconfined {
                assert_eq!(
                    nodump_result,
                    Confinement::Confined(ConfinementReason::UnreadableEvidence)
                );
            }

            // 4. Child in a new user namespace (if unprivileged userns is
            // enabled on this kernel) MUST fail closed as Confined.
            let mut userns_child = spawn_helper(&socket, "userns", || Ok(()));
            let (mut userns_stream, tag) = accept_tag(&listener);
            if &tag == b"ready" {
                let userns_peer = peer_credentials(&userns_stream).expect("userns peer creds");
                let userns_result = socket_peer_confinement(&userns_stream, userns_peer);
                let _ = userns_stream.write_all(b"x");
                assert!(
                    !userns_result.is_unconfined(),
                    "userns child must fail closed"
                );
            } else {
                assert_eq!(&tag, b"skip!");
            }
            let _ = userns_child.wait();

            // 5. Exited-before-inspection peer MUST fail closed via SO_PEERPIDFD.
            let mut fast_child = spawn_helper(&socket, "exit_fast", || Ok(()));
            let (fast_stream, _) = listener.accept().expect("accept fast child");
            let fast_peer = peer_credentials(&fast_stream).expect("fast peer creds");
            let _ = fast_child.wait();
            let fast_result = socket_peer_confinement(&fast_stream, fast_peer);
            assert!(
                !fast_result.is_unconfined(),
                "exited child must fail closed"
            );
            if plain_result == Confinement::Unconfined {
                assert_eq!(
                    fast_result,
                    Confinement::Confined(ConfinementReason::PeerExited)
                );
            }
        }
    }
}
