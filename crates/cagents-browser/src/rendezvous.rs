//! Where the windows of one cagents instance find the browser host they share.
//!
//! Chromium runs one process per profile, so the profile directory, which only
//! the person can enter, is the meeting point. A host holds [`LOCK`] there from
//! before Chromium starts until the process is gone, and listens at [`SOCKET`]
//! while it takes windows. A window connects first and starts a host only when
//! none listens; of two hosts started at once, the one without the lock sends
//! its window to the other.

use std::{
    ffi::OsStr,
    io,
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd},
        unix::{ffi::OsStrExt, net::UnixStream},
    },
    path::{Path, PathBuf},
    sync::OnceLock,
    time::{Duration, Instant},
};

use cagents_os::{
    hosted_peer::{self, OwnChildren},
    pinned_process::{self, PinnedProcess},
};
use rustix::{
    fs::{AtFlags, FlockOperation, Mode, OFlags},
    net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType},
};

use crate::transport::Channel;

const LOCK: &str = "host.lock";
const SOCKET: &str = "host.sock";
/// Windows that may wait to be taken at once.
const BACKLOG: i32 = 32;
/// Between two looks at a host that is starting or ending.
const RETRY: Duration = Duration::from_millis(50);

fn open_directory(profile: &Path) -> io::Result<OwnedFd> {
    Ok(rustix::fs::open(
        profile,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?)
}

/// The socket's address, by the directory's descriptor: an address holds 108
/// bytes, and a profile's path can be longer.
fn address(directory: &OwnedFd) -> io::Result<SocketAddrUnix> {
    Ok(SocketAddrUnix::new(format!(
        "/proc/self/fd/{}/{SOCKET}",
        directory.as_raw_fd()
    ))?)
}

fn socket(flags: SocketFlags) -> io::Result<OwnedFd> {
    Ok(rustix::net::socket_with(
        AddressFamily::UNIX,
        SocketType::SEQPACKET,
        SocketFlags::CLOEXEC | flags,
        None,
    )?)
}

/// Connects to the host that listens for `profile`, or `None` when none does.
///
/// # Errors
///
/// Fails when whether one listens can't be told, and with
/// [`io::ErrorKind::WouldBlock`] when one does and has taken nobody for long:
/// waiting for it could last.
pub fn connect(profile: &Path) -> io::Result<Option<Channel>> {
    let directory = match open_directory(profile) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        opened => opened?,
    };
    let socket = socket(SocketFlags::NONBLOCK)?;
    match rustix::net::connect(&socket, &address(&directory)?) {
        Ok(()) => {
            rustix::io::ioctl_fionbio(&socket, false)?;
            Ok(Some(Channel::from_fd(socket)))
        }
        // None was ever there, or one ended and left its socket.
        Err(rustix::io::Errno::NOENT | rustix::io::Errno::CONNREFUSED) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// How long what started this process may take to be gone, once it matters.
const LAUNCH: Duration = Duration::from_secs(10);

/// Whether this process runs in a session cagents hosts, as an agent's
/// development instance does, or `None` when that can't be told yet.
///
/// A window opened from the tray looks as if it did until its launcher, which the
/// daemon started, exits. So a yes counts only [`LAUNCH`] after this was first
/// asked, and only a no is kept: a yes taken too early would let agents in for
/// good.
pub fn hosted() -> Option<bool> {
    static NOT_HOSTED: OnceLock<()> = OnceLock::new();
    static ASKED: OnceLock<Instant> = OnceLock::new();
    if NOT_HOSTED.get().is_some() {
        return Some(false);
    }
    let asked = *ASKED.get_or_init(Instant::now);
    let hosted = hosted_peer::is_self_hosted();
    if matches!(hosted, Ok(false)) {
        let _ = NOT_HOSTED.set(());
        return Some(false);
    }
    // Nothing leaves a session's scope.
    let for_good = hosted_peer::in_session_scope(std::process::id()).unwrap_or(false);
    (for_good || asked.elapsed() >= LAUNCH).then_some(matches!(hosted, Ok(true)))
}

/// As [`hosted`], waiting until it can be told. A window does before it connects,
/// or the host would refuse it.
pub fn self_hosted() -> bool {
    loop {
        if let Some(hosted) = hosted() {
            return hosted;
        }
        std::thread::sleep(RETRY);
    }
}

/// Whether the process at the other end of `channel` may share the browser: one
/// of the person's own, or, where cagents itself runs in a session it hosts, as
/// an agent's development instance does, any of the person's user.
///
/// # Errors
///
/// Fails when that can't be told, which must be taken for a no.
pub fn admits(channel: &Channel) -> io::Result<bool> {
    let socket = UnixStream::from(channel.as_fd().try_clone_to_owned()?);
    let peer = pinned_process::peer_credentials(&socket)?;
    if peer.uid != rustix::process::getuid().as_raw() {
        return Ok(false);
    }
    Ok(self_hosted() || !hosted_peer::is_hosted(&socket, peer, OwnChildren::AsSelf)?)
}

/// The profile, held by this process alone among hosts.
#[derive(Debug)]
pub struct Claim {
    directory: OwnedFd,
    /// Released when it closes.
    _lock: OwnedFd,
}

/// Whose the profile is.
#[derive(Debug)]
pub enum Claimed {
    Ours(Claim),
    /// Another host listens for windows.
    Shared,
    /// Another host has it and took none within the time given.
    Held,
}

impl Claim {
    fn try_new(profile: &Path) -> io::Result<Option<Self>> {
        let directory = open_directory(profile)?;
        let lock = rustix::fs::openat(
            &directory,
            LOCK,
            OFlags::RDWR | OFlags::CREATE | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::RUSR | Mode::WUSR,
        )?;
        match rustix::fs::flock(&lock, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => Ok(Some(Self {
                directory,
                _lock: lock,
            })),
            Err(rustix::io::Errno::WOULDBLOCK) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Takes the profile, waiting up to `patience` for a host that is ending to
    /// be gone or for one that is starting to listen.
    ///
    /// # Errors
    ///
    /// Fails when the profile's directory can't be used.
    pub fn take(profile: &Path, patience: Duration) -> io::Result<Claimed> {
        let deadline = Instant::now() + patience;
        loop {
            if let Some(claim) = Self::try_new(profile)? {
                return Ok(Claimed::Ours(claim));
            }
            // Dropped at once: the window connects for itself.
            match connect(profile) {
                Ok(None) => {}
                Err(error) if error.kind() != io::ErrorKind::WouldBlock => return Err(error),
                Ok(Some(_)) | Err(_) => return Ok(Claimed::Shared),
            }
            if Instant::now() >= deadline {
                return Ok(Claimed::Held);
            }
            std::thread::sleep(RETRY);
        }
    }

    /// Listens for windows, in place of a socket an earlier host left.
    ///
    /// # Errors
    ///
    /// Fails when the socket can't be made.
    pub fn listen(self) -> io::Result<Door> {
        // The lock is ours, so no host listens there.
        match rustix::fs::unlinkat(&self.directory, SOCKET, AtFlags::empty()) {
            Ok(()) | Err(rustix::io::Errno::NOENT) => {}
            Err(error) => return Err(error.into()),
        }
        let listener = socket(SocketFlags::empty())?;
        rustix::net::bind(&listener, &address(&self.directory)?)?;
        // Before it listens, so nobody connects by the wider mode.
        rustix::fs::chmodat(
            &self.directory,
            SOCKET,
            Mode::RUSR | Mode::WUSR,
            AtFlags::empty(),
        )?;
        rustix::net::listen(&listener, BACKLOG)?;
        Ok(Door {
            claim: self,
            listener,
        })
    }
}

/// Where a host takes windows. The profile stays claimed until it is dropped,
/// so a host keeps it until the process ends.
#[derive(Debug)]
pub struct Door {
    claim: Claim,
    listener: OwnedFd,
}

/// Readable when someone waits to be taken.
impl AsFd for Door {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.listener.as_fd()
    }
}

impl Door {
    /// Waits for the next to connect, which [`admits`] has yet to pass. `None`
    /// once the door is closed.
    ///
    /// # Errors
    ///
    /// Fails when the socket does.
    pub fn accept(&self) -> io::Result<Option<Channel>> {
        loop {
            match rustix::net::accept_with(&self.listener, SocketFlags::CLOEXEC) {
                Ok(socket) => return Ok(Some(Channel::from_fd(socket))),
                Err(rustix::io::Errno::INTR | rustix::io::Errno::CONNABORTED) => {}
                // What accepting on a socket shut down says.
                Err(rustix::io::Errno::INVAL) => return Ok(None),
                Err(error) => return Err(error.into()),
            }
        }
    }

    /// Takes no more windows. One still waiting to be taken finds its socket
    /// closed and starts over.
    pub fn close(&self) {
        let _ = rustix::fs::unlinkat(&self.claim.directory, SOCKET, AtFlags::empty());
        let _ = rustix::net::shutdown(&self.listener, rustix::net::Shutdown::Both);
    }
}

/// The process Chromium's own lock on `profile` names, which a host of a
/// version that shares none holds. `None` when no live process on this machine
/// does.
///
/// # Errors
///
/// Fails when the process can't be looked at.
pub fn chromium_holder(profile: &Path) -> io::Result<Option<PinnedProcess>> {
    let target: PathBuf = match std::fs::read_link(profile.join("SingletonLock")) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        read => read?,
    };
    let Some(pid) = holder_pid(
        target.as_os_str(),
        rustix::system::uname().nodename().to_bytes(),
    ) else {
        return Ok(None);
    };
    match PinnedProcess::open(pid) {
        Ok(process) => Ok(Some(process)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// The computer name Chromium's own lock on `profile` gives, if that isn't this
/// computer's: it was renamed while a browser ran, or the profile is on a disk
/// that another one uses too. Chromium doesn't take such a lock over, whether or
/// not its holder is still there.
pub fn held_under_other_name(profile: &Path) -> Option<String> {
    let target = std::fs::read_link(profile.join("SingletonLock")).ok()?;
    other_name(
        target.as_os_str(),
        rustix::system::uname().nodename().to_bytes(),
    )
}

/// The name in a lock's `target`, `HOST-PID`, unless it is this `host`.
fn other_name(target: &OsStr, host: &[u8]) -> Option<String> {
    let target = target.as_bytes();
    let (name, pid) = target.split_at(target.iter().rposition(|byte| *byte == b'-')?);
    let numbered = pid.len() > 1 && pid[1..].iter().all(u8::is_ascii_digit);
    (numbered && !name.is_empty() && name != host)
        .then(|| String::from_utf8_lossy(name).into_owned())
}

/// The process a lock's `target`, `HOST-PID`, names on this `host`.
fn holder_pid(target: &OsStr, host: &[u8]) -> Option<u32> {
    let pid = target.as_bytes().strip_prefix(host)?.strip_prefix(b"-")?;
    std::str::from_utf8(pid)
        .ok()?
        .parse()
        .ok()
        .filter(|pid| *pid > 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::Request;

    const SOON: Duration = Duration::from_millis(1);

    fn door(profile: &Path) -> Door {
        match Claim::take(profile, SOON).unwrap() {
            Claimed::Ours(claim) => claim.listen().unwrap(),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_window_reaches_the_host_that_listens() {
        let profile = tempfile::tempdir().unwrap();
        assert!(connect(profile.path()).unwrap().is_none());
        let door = door(profile.path());
        let window = connect(profile.path()).unwrap().unwrap();
        let taken = door.accept().unwrap().unwrap();
        window.send(&Request::Ping { serial: 7 }, &[]).unwrap();
        assert_eq!(
            taken.recv::<Request>().unwrap().unwrap().message,
            Request::Ping { serial: 7 }
        );
    }

    #[test]
    fn only_this_user_can_open_the_socket_and_the_lock() {
        use std::os::unix::fs::PermissionsExt;
        let profile = tempfile::tempdir().unwrap();
        let _door = door(profile.path());
        for name in [LOCK, SOCKET] {
            let mode = std::fs::symlink_metadata(profile.path().join(name))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "{name}");
        }
    }

    /// The second host's window is sent to the first while it listens; once it
    /// takes no more, the profile is held until the first is gone.
    #[test]
    fn one_host_has_the_profile_at_a_time() {
        let profile = tempfile::tempdir().unwrap();
        let first = door(profile.path());
        let claimed = || Claim::take(profile.path(), SOON).unwrap();
        assert!(matches!(claimed(), Claimed::Shared));
        first.close();
        assert!(matches!(claimed(), Claimed::Held));
        drop(first);
        assert!(matches!(claimed(), Claimed::Ours(_)));
    }

    #[test]
    fn a_host_waits_for_one_that_is_ending() {
        let profile = tempfile::tempdir().unwrap();
        let ending = door(profile.path());
        ending.close();
        let gone = std::thread::spawn(move || {
            std::thread::sleep(RETRY * 2);
            drop(ending);
        });
        assert!(matches!(
            Claim::take(profile.path(), Duration::from_secs(20)).unwrap(),
            Claimed::Ours(_)
        ));
        gone.join().unwrap();
    }

    /// A window that connected but wasn't taken reads the end of the stream
    /// rather than waiting for good.
    #[test]
    fn closing_turns_away_whoever_waits_and_wakes_the_accepter() {
        let profile = tempfile::tempdir().unwrap();
        let door = door(profile.path());
        std::thread::scope(|scope| {
            let accepting = scope.spawn(|| while door.accept().unwrap().is_some() {});
            door.close();
            accepting.join().unwrap();
        });
        assert!(connect(profile.path()).unwrap().is_none());
        drop(door);

        let late = self::door(profile.path());
        let window = connect(profile.path()).unwrap().unwrap();
        late.close();
        drop(late);
        assert!(!matches!(window.recv::<Request>(), Ok(Some(_))));
    }

    #[test]
    fn a_socket_a_dead_host_left_is_replaced() {
        let profile = tempfile::tempdir().unwrap();
        let dead = door(profile.path());
        // Gone without closing, as a crash is.
        drop(dead);
        assert!(profile.path().join(SOCKET).exists());
        assert!(connect(profile.path()).unwrap().is_none());
        let door = door(profile.path());
        assert!(connect(profile.path()).unwrap().is_some());
        drop(door);
    }

    #[test]
    fn a_window_and_a_host_of_one_kind_admit_each_other() {
        let profile = tempfile::tempdir().unwrap();
        let door = door(profile.path());
        let window = connect(profile.path()).unwrap().unwrap();
        let taken = door.accept().unwrap().unwrap();
        assert!(admits(&window).unwrap());
        assert!(admits(&taken).unwrap());
    }

    /// As from the tray: the daemon's child starts the window and exits.
    #[test]
    fn a_window_whose_launcher_is_the_daemons_isnt_hosted_once_that_is_gone() {
        const SAYS: &str = "CAGENTS_TEST_LAUNCHED_SAYS";
        if let Some(says) = std::env::var_os(SAYS) {
            let before = hosted_peer::is_self_hosted().unwrap();
            let after = self_hosted();
            std::fs::write(&says, format!("{before} {after}\n")).unwrap();
            return;
        }
        if hosted_peer::is_self_hosted().unwrap() {
            eprintln!("skipped: this session is one cagents hosts");
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let daemon = directory.path().join("cagentsd");
        // The kernel names a process by the link it was started by.
        std::os::unix::fs::symlink("/bin/sh", &daemon).unwrap();
        let says = directory.path().join("says");
        let status = std::process::Command::new(&daemon)
            .args(["-c", r#""$0" --exact "$1" & sleep 1"#])
            .arg(std::env::current_exe().unwrap())
            .arg(concat!(
                "rendezvous::tests::",
                "a_window_whose_launcher_is_the_daemons_isnt_hosted_once_that_is_gone"
            ))
            .env(SAYS, &says)
            .status()
            .unwrap();
        assert!(status.success());
        let deadline = Instant::now() + LAUNCH * 2;
        let said = loop {
            match std::fs::read_to_string(&says) {
                Ok(said) if said.ends_with('\n') => break said,
                _ => assert!(Instant::now() < deadline, "the window said nothing"),
            }
            std::thread::sleep(RETRY);
        };
        assert_eq!(said, "true false\n");
    }

    #[test]
    fn chromiums_lock_names_a_process_of_this_machine() {
        let pid = |target: &str| holder_pid(OsStr::new(target), b"desk-top");
        assert_eq!(pid("desk-top-4321"), Some(4321));
        assert_eq!(pid("other-4321"), None);
        assert_eq!(pid("desk-top-"), None);
        assert_eq!(pid("desk-top-1"), None);
    }

    #[test]
    fn chromiums_lock_may_name_another_computer() {
        let name = |target: &str| other_name(OsStr::new(target), b"desk-top");
        assert_eq!(name("old-name-4321").as_deref(), Some("old-name"));
        assert_eq!(name("desk-4321").as_deref(), Some("desk"));
        assert_eq!(name("desk-top-4321"), None);
        assert_eq!(name("desk-top"), None);
        assert_eq!(name("old-"), None);
        assert_eq!(name("-4321"), None);

        let profile = tempfile::tempdir().unwrap();
        assert_eq!(held_under_other_name(profile.path()), None);
        // No computer has this name.
        std::os::unix::fs::symlink("no such name-4321", profile.path().join("SingletonLock"))
            .unwrap();
        assert_eq!(
            held_under_other_name(profile.path()).as_deref(),
            Some("no such name")
        );
    }
}
