//! A process addressed by its identity rather than by its reusable number.
//!
//! A numeric pid names whichever process holds it *now*. Between reading a pid
//! from a lease and signalling it, the process can exit and the number can be
//! handed to an unrelated one, so every decision here is made through a pin
//! taken once and checked again before it is acted on.
//!
//! * On Linux the pin is a pidfd. It refers to one process for its whole
//!   lifetime, polls readable once that process exits, and `pidfd_send_signal`
//!   never reaches a successor.
//! * Darwin has no pidfd. The pin is a kqueue holding one `EVFILT_PROC`
//!   `NOTE_EXIT` registration, which the kernel binds to the process itself,
//!   together with the process's start time. Nothing ever takes the exit event
//!   off the queue, so, like a pidfd, the kqueue polls readable from the moment
//!   the process exits and stays readable for good. A signal is sent only
//!   while it is not; the one gap left is the instant between that check and
//!   `kill`, which would need the process to exit and its pid to be reissued
//!   within it. Darwin issues pids sequentially across a space of 99 999, so
//!   that would take the whole space wrapping in microseconds. A
//!   [`PinnedChild`] has no such gap: an unreaped child keeps its pid.
//!
//! Either way the pin's [`exit_readiness`](PinnedProcess::exit_readiness)
//! descriptor is what a poll loop waits on.

#[cfg(target_os = "linux")]
use std::fs;
#[cfg(feature = "host")]
use std::process::{Child, ExitStatus};
use std::{
    fs::Metadata,
    io,
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd},
        unix::{fs::MetadataExt, net::UnixStream},
    },
    path::PathBuf,
    time::Duration,
};

/// The credentials the kernel recorded for the other end of a local socket
/// when it connected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerCredentials {
    pub uid: u32,
    pub pid: u32,
}

/// The peer's credentials, as the kernel recorded them at `connect` time.
///
/// # Errors
///
/// Returns the underlying error when the socket cannot be queried, and
/// `InvalidData` when the kernel's answer is not the expected record.
#[cfg(target_os = "linux")]
pub fn peer_credentials(stream: &UnixStream) -> io::Result<PeerCredentials> {
    // SAFETY: all-zero bytes are a valid `ucred`, which getsockopt overwrites.
    let mut credentials: libc::ucred = unsafe { std::mem::zeroed() };
    let mut length = libc::socklen_t::try_from(std::mem::size_of::<libc::ucred>())
        .expect("ucred fits socklen_t");
    // SAFETY: both buffers are writable, sized as declared, and the stream owns
    // a live socket.
    if unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut credentials).cast(),
            &mut length,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    if length as usize != std::mem::size_of::<libc::ucred>() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the kernel returned a short peer credential",
        ));
    }
    let pid = u32::try_from(credentials.pid)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid peer pid"))?;
    Ok(PeerCredentials {
        uid: credentials.uid,
        pid,
    })
}

/// The peer's credentials.
///
/// Darwin splits them across two options. `LOCAL_PEERCRED` answers the
/// effective uid recorded at `connect`, as Linux does. `LOCAL_PEERPID` does
/// not: it names the last process to use the peer's socket, which a server
/// socket takes from its listener. After the peer closes, the option may
/// return the last recorded pid or fail with `ENOTCONN`. The pid is only a
/// candidate; every caller compares it to
/// an owner it has already proven, or pins it and then verifies the peer's
/// proof.
///
/// # Errors
///
/// Returns the underlying error when the socket cannot be queried, and
/// `InvalidData` when the kernel's answer is not the expected record.
#[cfg(target_os = "macos")]
pub fn peer_credentials(stream: &UnixStream) -> io::Result<PeerCredentials> {
    let uid = peer_uid(stream)?;
    let mut pid: libc::pid_t = 0;
    let mut length = libc::socklen_t::try_from(std::mem::size_of::<libc::pid_t>())
        .expect("pid_t fits socklen_t");
    // SAFETY: both buffers are writable, sized as declared, and the stream owns
    // a live socket.
    if unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&raw mut pid).cast(),
            &mut length,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    let pid = u32::try_from(pid)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid peer pid"))?;
    Ok(PeerCredentials { uid, pid })
}

/// The peer's effective uid, as the kernel recorded it at `connect` time. It
/// reads only `LOCAL_PEERCRED`, so it still answers after the peer closes.
///
/// # Errors
///
/// Returns the underlying error when the socket cannot be queried, and
/// `InvalidData` when the kernel's answer is not the expected record.
#[cfg(target_os = "macos")]
pub fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    /// `XUCRED_VERSION` from `<sys/ucred.h>`.
    const XUCRED_VERSION: libc::c_uint = 0;
    // SAFETY: all-zero bytes are a valid `xucred`, which getsockopt overwrites.
    let mut credentials: libc::xucred = unsafe { std::mem::zeroed() };
    let mut length = libc::socklen_t::try_from(std::mem::size_of::<libc::xucred>())
        .expect("xucred fits socklen_t");
    // SAFETY: both buffers are writable, sized as declared, and the stream owns
    // a live socket.
    if unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_LOCAL,
            libc::LOCAL_PEERCRED,
            (&raw mut credentials).cast(),
            &mut length,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    let version = credentials.cr_version;
    if length as usize != std::mem::size_of::<libc::xucred>() || version != XUCRED_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the kernel returned an unexpected peer credential",
        ));
    }
    Ok(credentials.cr_uid)
}

/// The peer's effective uid, as the kernel recorded it at `connect` time.
///
/// # Errors
///
/// As [`peer_credentials`].
#[cfg(all(target_os = "linux", feature = "host"))]
pub fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    peer_credentials(stream).map(|credentials| credentials.uid)
}

/// The terminal `/dev/tty` stands for in this process.
///
/// # Errors
///
/// Returns `NotFound` when this process has no controlling terminal, and the
/// underlying error when its record cannot be read.
#[cfg(target_os = "macos")]
pub fn controlling_terminal() -> io::Result<libc::dev_t> {
    // Darwin's `NODEV`.
    const NONE: libc::dev_t = -1;
    match imp::bsd_info(std::process::id())?.e_tdev as libc::dev_t {
        NONE => Err(io::Error::from(io::ErrorKind::NotFound)),
        terminal => Ok(terminal),
    }
}

/// Which of two processes [`peer_credentials`] names for the end of a
/// socketpair that `creator` made and handed to `recipient`, once `recipient`
/// has used it. Linux records the creator when the pair is made and never
/// changes it; Darwin names the last process to use the end, which is then
/// `recipient`.
#[cfg(feature = "host")]
pub fn handed_end_peer<T>(creator: T, recipient: T) -> T {
    #[cfg(target_os = "linux")]
    {
        let _ = recipient;
        creator
    }
    #[cfg(target_os = "macos")]
    {
        let _ = creator;
        recipient
    }
}

/// One process, pinned when it was opened.
#[derive(Debug)]
pub struct PinnedProcess {
    pid: u32,
    pin: imp::Pin,
}

impl PinnedProcess {
    /// Pins the socket's kernel peer where the platform provides that pin.
    /// The caller has already read the peer credentials from this socket.
    /// Older Linux and Darwin resolve the peer's numeric PID instead.
    #[cfg(feature = "peer-scope")]
    pub fn socket_peer(stream: &UnixStream, pid: u32) -> io::Result<Self> {
        #[cfg(target_os = "linux")]
        {
            let mut fd: libc::c_int = -1;
            let mut length = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
            // SAFETY: fd and length describe a live c_int buffer, and a
            // successful SO_PEERPIDFD returns a fresh descriptor.
            let result = unsafe {
                libc::getsockopt(
                    stream.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_PEERPIDFD,
                    (&raw mut fd).cast(),
                    &mut length,
                )
            };
            if result == 0 {
                // SAFETY: the successful call transferred the descriptor.
                let fd = unsafe { OwnedFd::from_raw_fd(fd) };
                return Ok(Self::from_pidfd(pid, fd));
            }
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::ENOPROTOOPT) {
                return Err(error);
            }
        }
        #[cfg(target_os = "macos")]
        let _ = stream;
        Self::open_unreaped(pid)
    }

    /// Pins the process that holds `pid` now.
    ///
    /// # Errors
    ///
    /// Returns `NotFound` when no such process exists (or it has already
    /// exited), `InvalidInput` for pid 0 or 1, and the underlying error for
    /// every other failure.
    pub fn open(pid: u32) -> io::Result<Self> {
        let process = Self::open_unreaped(pid)?;
        if process.exited()? {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        }
        Ok(process)
    }

    /// Pins the process that holds `pid` now, even one that has exited and
    /// waits, as a zombie, for its parent to reap it. Such a pin reads as
    /// exited from the start.
    ///
    /// A zombie is pinned by its start time alone, since Darwin refuses to
    /// watch one. Confirm the pin names the process you meant, as a recorded
    /// start time does, before acting on it.
    ///
    /// # Errors
    ///
    /// As [`open`](Self::open), except that an unreaped zombie is pinned.
    pub fn open_unreaped(pid: u32) -> io::Result<Self> {
        if pid <= 1 || libc::pid_t::try_from(pid).is_err() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid pid"));
        }
        Ok(Self {
            pid,
            pin: imp::Pin::open(pid)?,
        })
    }

    /// Adopts a pidfd for `pid` that the kernel or a trusted peer handed
    /// over, such as one received with `SCM_RIGHTS` or from
    /// `SO_PEERPIDFD`. Its process is whichever one the descriptor names.
    #[cfg(target_os = "linux")]
    #[cfg(feature = "peer-scope")]
    pub fn from_pidfd(pid: u32, pidfd: OwnedFd) -> Self {
        Self {
            pid,
            pin: imp::Pin { pidfd },
        }
    }

    /// Pins the process that holds `pid`, provided it is the one that started
    /// at `started` ticks, as [`started_ticks`](Self::started_ticks) read it.
    /// Otherwise that process is gone, and the pin says so: it reads as
    /// exited and reaped, and never signals whatever holds the pid now.
    ///
    /// # Errors
    ///
    /// Returns the underlying error when the process cannot be looked up or
    /// the pin cannot be made.
    #[cfg(target_os = "macos")]
    #[cfg(feature = "host")]
    pub fn open_started(pid: u32, started: u64) -> io::Result<Self> {
        let pin = match Self::open_unreaped(pid) {
            Ok(process) if process.started_ticks() == started => return Ok(process),
            Ok(_) => imp::Pin::gone(started)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => imp::Pin::gone(started)?,
            Err(error) => return Err(error),
        };
        Ok(Self { pid, pin })
    }

    /// Pins a live process at the given start epoch without waiting for XNU
    /// to publish an exiting process's zombie record.
    #[cfg(all(target_os = "macos", feature = "host"))]
    pub fn open_live_started(pid: u32, started: u64) -> io::Result<Self> {
        if pid <= 1 || libc::pid_t::try_from(pid).is_err() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid pid"));
        }
        let pin = imp::Pin::open_with_zombies(pid, false)?;
        let process = Self { pid, pin };
        if process.started_ticks() != started || process.exited()? {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        }
        Ok(process)
    }

    /// A second pin of the same process, sharing its exit readiness.
    ///
    /// # Errors
    ///
    /// Returns the underlying error when the pin cannot be duplicated.
    #[cfg(feature = "host")]
    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            pid: self.pid,
            pin: self.pin.try_clone()?,
        })
    }

    /// A descriptor that polls readable (`POLLIN`) once the pinned process has
    /// exited, and from then on for as long as the pin lives, whether or not
    /// anything has looked at it. It is only ever polled: reading it, or
    /// anything else, would consume what it reports.
    pub fn exit_readiness(&self) -> BorrowedFd<'_> {
        self.pin.descriptor().as_fd()
    }

    /// Whether the process is gone for good: exited and reaped, so not even a
    /// zombie holds its pid any longer.
    ///
    /// # Errors
    ///
    /// Returns the underlying error when the pin cannot be queried.
    #[cfg(feature = "host")]
    pub fn reaped(&self) -> io::Result<bool> {
        self.pin.reaped(self.pid)
    }

    /// The number the process held when it was pinned.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Whether the pinned process has exited. A zombie has exited.
    ///
    /// # Errors
    ///
    /// Returns the underlying error when the pin cannot be queried.
    pub fn exited(&self) -> io::Result<bool> {
        ready(self.exit_readiness(), Duration::ZERO)
    }

    /// Waits up to `timeout` for the pinned process to exit, answering whether
    /// it did. A signal interrupting the wait does not cut it short.
    ///
    /// # Errors
    ///
    /// Returns the underlying error when the pin cannot be waited on.
    pub fn wait_for_exit(&self, timeout: Duration) -> io::Result<bool> {
        self.wait_for_exit_until(std::time::Instant::now() + timeout)
    }

    pub fn wait_for_exit_until(&self, deadline: std::time::Instant) -> io::Result<bool> {
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            match ready(self.exit_readiness(), remaining) {
                Ok(exited) if exited || remaining.is_zero() => return Ok(exited),
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    }

    /// Signals exactly the pinned process; a successor to its pid is never
    /// addressed. `Ok(false)` means it is gone. A zombie may still answer
    /// `Ok(true)` on Linux, where the signal reaches it and does nothing.
    ///
    /// # Errors
    ///
    /// Returns the underlying error for any failure other than the process
    /// being gone.
    pub fn signal(&self, signal: libc::c_int) -> io::Result<bool> {
        self.pin.signal(self.pid, signal)
    }

    /// The effective uid of the pinned process.
    ///
    /// # Errors
    ///
    /// Returns `NotFound` when the process has exited, so the answer can never
    /// describe a successor.
    pub fn uid(&self) -> io::Result<u32> {
        self.while_running(self.pin.uid(self.pid))
    }

    /// The executable the pinned process is running.
    ///
    /// # Errors
    ///
    /// Returns `NotFound` when the process has exited, so the answer can never
    /// describe a successor.
    pub fn executable(&self) -> io::Result<PathBuf> {
        self.while_running(self.pin.executable(self.pid))
    }

    /// Whether the pinned process holds a descriptor open on the inode
    /// `expected` describes.
    ///
    /// # Errors
    ///
    /// Returns `NotFound` when the process has exited, so the answer can never
    /// describe a successor.
    pub fn holds_open(&self, expected: &Metadata) -> io::Result<bool> {
        self.while_running(self.pin.holds_open(self.pid, expected))
    }

    /// The pinned process's arguments and environment, and whether it wrote
    /// over them.
    ///
    /// # Errors
    ///
    /// Returns `NotFound` when the process has exited, so the answer can never
    /// describe a successor.
    #[cfg(all(target_os = "macos", feature = "host"))]
    pub fn arguments(&self) -> io::Result<crate::process::inspect::Arguments> {
        self.while_running(crate::process::inspect::arguments(self.pid).map_err(vanished))
    }

    /// The pinned process's arguments, each followed by a NUL, the program
    /// first: what Linux's `/proc/<pid>/cmdline` holds. A process that renamed
    /// itself shows that name instead, so to conclude anything from what is
    /// missing here, read [`Self::arguments`].
    ///
    /// # Errors
    ///
    /// Returns `NotFound` when the process has exited, so the answer can never
    /// describe a successor.
    #[cfg(all(target_os = "macos", feature = "host"))]
    pub fn command_line(&self) -> io::Result<Vec<u8>> {
        self.arguments().map(|read| read.command_line())
    }

    #[cfg(all(target_os = "linux", feature = "peer-scope"))]
    pub fn parent_pid(&self) -> io::Result<u32> {
        self.while_running(crate::process::stat::parent_of(
            &std::path::Path::new("/proc").join(self.pid.to_string()),
        ))
    }

    #[cfg(all(target_os = "macos", feature = "peer-scope"))]
    pub fn parent_pid(&self) -> io::Result<u32> {
        self.while_running(imp::bsd_info(self.pid).map(|info| info.pbi_ppid))
    }

    /// The kernel's process name, available when executable lookup is denied.
    #[cfg(feature = "peer-scope")]
    pub fn command_name(&self) -> io::Result<Vec<u8>> {
        #[cfg(target_os = "linux")]
        let name = fs::read(format!("/proc/{}/comm", self.pid)).map(|mut name| {
            if name.last() == Some(&b'\n') {
                name.pop();
            }
            name
        });
        #[cfg(target_os = "macos")]
        let name = imp::bsd_info(self.pid).map(|info| {
            info.pbi_comm
                .into_iter()
                .map(|byte| byte as u8)
                .take_while(|byte| *byte != 0)
                .collect()
        });
        self.while_running(name)
    }

    /// Foreground group of the expected controlling terminal of this root.
    #[cfg(all(target_os = "macos", feature = "host"))]
    pub fn terminal_foreground_group(&self, device: u64) -> Option<libc::pid_t> {
        let info = self.while_running(imp::bsd_info(self.pid)).ok()?;
        let group = libc::pid_t::try_from(info.e_tpgid).ok()?;
        (u64::from(info.e_tdev) == device && group > 0).then_some(group)
    }

    /// The files the pinned process holds open.
    ///
    /// # Errors
    ///
    /// Returns `NotFound` when the process has exited, so the answer can never
    /// describe a successor.
    #[cfg(all(target_os = "macos", feature = "host"))]
    pub fn open_files(&self) -> io::Result<Vec<crate::process::inspect::OpenFile>> {
        self.while_running(imp::open_files(self.pid))
    }

    /// Whether `other` pins the same process as this pin. Both must still be
    /// running: a number reused after an exit names a different process, and
    /// neither pin can vouch for the other once its own process is gone.
    ///
    /// # Errors
    ///
    /// Returns the underlying error when either pin cannot be queried.
    pub fn is_same_process(&self, other: &Self) -> io::Result<bool> {
        Ok(self.pid == other.pid && !self.exited()? && !other.exited()?)
    }

    /// When the pinned process started, in `mach_absolute_time` ticks since
    /// boot: with the pid, an identity no later process can share.
    #[cfg(target_os = "macos")]
    pub fn started_ticks(&self) -> u64 {
        self.pin.started_ticks()
    }

    /// What `read` found, while the pinned process is still running. A read
    /// that fails because the process exited under it reports `NotFound`,
    /// whatever error the platform gave for the vanished process.
    fn while_running<T>(&self, read: io::Result<T>) -> io::Result<T> {
        match read {
            Ok(value) => {
                self.still_running()?;
                Ok(value)
            }
            Err(_) if self.exited()? => Err(io::Error::from(io::ErrorKind::NotFound)),
            Err(error) => Err(error),
        }
    }

    fn still_running(&self) -> io::Result<()> {
        if self.exited()? {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        }
        Ok(())
    }
}

/// One of this process's own children, pinned while it is still unreaped.
///
/// An unreaped child keeps its pid, so on every platform this pin addresses
/// exactly that child: on Darwin too, a signal sent after its exit check can
/// reach nothing but the child or its zombie. That holds for as long as no
/// other thread reaps the child while one signals it, as with
/// [`std::process::Child`] itself.
#[derive(Debug)]
#[cfg(feature = "host")]
pub struct PinnedChild {
    process: PinnedProcess,
}

#[cfg(feature = "host")]
impl PinnedChild {
    /// Pins `child`. Call it before anything can reap the child.
    ///
    /// # Errors
    ///
    /// Returns `ECHILD` or [`io::ErrorKind::NotFound`] when `child` has
    /// already been reaped, and the underlying error for every other failure.
    pub fn of(child: &Child) -> io::Result<Self> {
        Self::of_pid(child.id())
    }

    /// Pins the child that holds `pid`, which must already be this process's
    /// child, such as one a PTY library spawned. The pin is checked to name an
    /// unreaped child of this process once it is taken: a pid that names one
    /// then named it throughout, as the caller started it before the call.
    ///
    /// # Errors
    ///
    /// Returns `ECHILD` when `pid` names no unreaped child of this process,
    /// and the underlying error for every other failure.
    pub fn of_pid(pid: u32) -> io::Result<Self> {
        let process = PinnedProcess::open_unreaped(pid)?;
        if !process.pin.is_unreaped_child(pid)? {
            return Err(io::Error::from_raw_os_error(libc::ECHILD));
        }
        Ok(Self { process })
    }

    /// The child's pid, reserved until it is reaped.
    pub fn pid(&self) -> u32 {
        self.process.pid
    }

    /// The pin as a process pin, for what does not depend on the child being
    /// this process's own.
    pub fn process(&self) -> &PinnedProcess {
        &self.process
    }

    /// The pin as a process pin, for a holder of pins of either kind.
    #[cfg(any(test, feature = "test-support"))]
    pub fn into_process(self) -> PinnedProcess {
        self.process
    }

    /// See [`PinnedProcess::exit_readiness`].
    pub fn exit_readiness(&self) -> BorrowedFd<'_> {
        self.process.exit_readiness()
    }

    /// See [`PinnedProcess::exited`]. A zombie has exited.
    ///
    /// # Errors
    ///
    /// Returns the underlying error when the pin cannot be queried.
    pub fn exited(&self) -> io::Result<bool> {
        self.process.exited()
    }

    /// Signals exactly the child; `Ok(false)` means it is gone.
    ///
    /// # Errors
    ///
    /// Returns the underlying error for any failure other than the child
    /// being gone.
    pub fn signal(&self, signal: libc::c_int) -> io::Result<bool> {
        self.process.signal(signal)
    }

    /// The child's exit status, read with `waitid`: `flags` must include
    /// `WEXITED`, and with `WNOWAIT` the child stays unreaped. `None` means
    /// it has not exited (only possible with `WNOHANG`).
    ///
    /// # Errors
    ///
    /// Returns the underlying error when the status cannot be read.
    pub fn exit_status(&self, flags: libc::c_int) -> io::Result<Option<ExitStatus>> {
        crate::process::identity::child_exit_status(
            self.process.pin.descriptor(),
            self.pid(),
            flags,
        )
    }

    /// A second pin of the same child.
    ///
    /// # Errors
    ///
    /// Returns the underlying error when the pin cannot be duplicated.
    #[cfg(any(test, feature = "test-support"))]
    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            process: self.process.try_clone()?,
        })
    }
}

/// Whether `descriptor` polls readable within `timeout`, rounding a
/// sub-millisecond rest up so a short wait cannot spin.
fn ready(descriptor: BorrowedFd<'_>, timeout: Duration) -> io::Result<bool> {
    let deadline = (!timeout.is_zero()).then(|| std::time::Instant::now() + timeout);
    loop {
        let remaining = deadline.map_or(Duration::ZERO, |until| {
            until.saturating_duration_since(std::time::Instant::now())
        });
        let mut poll = libc::pollfd {
            fd: descriptor.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let milliseconds = remaining
            .as_nanos()
            .div_ceil(1_000_000)
            .min(libc::c_int::MAX as u128) as libc::c_int;
        // SAFETY: one initialized pollfd for a descriptor the caller borrows for
        // the whole call.
        if unsafe { libc::poll(&mut poll, 1, milliseconds) } < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        // An unobservable pin proves nothing, least of all an exit.
        if poll.revents & (libc::POLLNVAL | libc::POLLERR) != 0 {
            return Err(io::Error::other("process exit cannot be observed"));
        }
        return Ok(poll.revents & (libc::POLLIN | libc::POLLHUP) != 0);
    }
}

/// A Darwin ancestry observation for a process outside the account. It is
/// pinned to an exit event and can read public process metadata. It cannot
/// authorize acting on a process or replace a pin for a same-account ancestor.
#[cfg(all(target_os = "macos", feature = "peer-scope"))]
pub struct ForeignAncestor {
    pid: u32,
    account: u32,
    watch: OwnedFd,
}

#[cfg(all(target_os = "macos", feature = "peer-scope"))]
impl ForeignAncestor {
    pub fn open(pid: u32, account: u32) -> io::Result<Self> {
        let ancestor = Self {
            pid,
            account,
            watch: imp::watch_exit(pid)?,
        };
        ancestor.parent_pid()?;
        Ok(ancestor)
    }

    pub fn parent_pid(&self) -> io::Result<u32> {
        let info = imp::short_bsd_info(self.pid)?;
        // A setuid process belonging to this account still needs the ordinary
        // ancestry inspection. A different UID is proved by the kernel.
        if info.pbsi_uid == self.account
            || info.pbsi_ruid == self.account
            || info.pbsi_svuid == self.account
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        if info.pbsi_pid != self.pid
            || info.pbsi_status == libc::SZOMB
            || ready(self.watch.as_fd(), Duration::ZERO)?
        {
            return Err(io::ErrorKind::NotFound.into());
        }
        Ok(info.pbsi_ppid)
    }
}

/// The pids of `pid`'s children, zombies included.
///
/// # Errors
///
/// Returns the underlying error when the children cannot be listed.
#[cfg(all(target_os = "macos", feature = "host"))]
pub fn children_of(pid: u32) -> io::Result<Vec<u32>> {
    imp::children(pid)
}

/// When `pid` started, in `mach_absolute_time` ticks since boot, read without
/// pinning it: with the pid, an identity no later process can share. As with
/// Linux's start ticks, a zombie still reads until its parent reaps it, and a
/// change of the wall clock moves nothing.
///
/// # Errors
///
/// Returns `NotFound` when no process holds `pid`, and the underlying error
/// for every other failure.
#[cfg(target_os = "macos")]
pub fn started_ticks_of(pid: u32) -> io::Result<u64> {
    imp::start_of(pid).map(imp::Start::ticks)
}

/// When, by the wall clock, the process that holds `pid` and started at
/// `ticks` (as [`started_ticks_of`] reads it) began. The kernel recorded the
/// time at fork, so a later change of the wall clock does not move it.
///
/// # Errors
///
/// Returns `NotFound` when that process no longer holds `pid`, including when
/// it has become a zombie, which keeps no record of its wall-clock start.
#[cfg(all(target_os = "macos", any(feature = "host", test)))]
pub(crate) fn wall_clock_start_of(pid: u32, ticks: u64) -> io::Result<std::time::SystemTime> {
    let info = imp::bsd_info(pid)?;
    // The caller read `ticks` from this pid before the record was read, and
    // the same process still holds the pid after: a pid can't be reused while
    // held, so no successor can have answered in between.
    if imp::start_of(pid)?.ticks() != ticks {
        return Err(io::Error::from(io::ErrorKind::NotFound));
    }
    let offset = std::time::Duration::from_secs(info.pbi_start_tvsec)
        + std::time::Duration::from_micros(info.pbi_start_tvusec);
    std::time::UNIX_EPOCH
        .checked_add(offset)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "process start is out of range"))
}

/// Whether the process that held `pid` from `ticks` (as [`started_ticks_of`]
/// reads it) has exited, counting a zombie its parent has not reaped yet.
/// XNU may stop answering for a process partway through its exit, slightly
/// before it becomes a zombie; that counts as exited too.
///
/// # Errors
///
/// Returns the underlying error when the process cannot be inspected.
#[cfg(target_os = "macos")]
pub fn exited_since(pid: u32, ticks: u64) -> io::Result<bool> {
    let still_started = || match imp::start_of(pid) {
        Ok(start) => Ok(start.ticks() == ticks),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    };
    if !still_started()? {
        return Ok(true);
    }
    // XNU keeps no BSD record for a zombie, though its usage still names it.
    let zombie = match imp::bsd_info(pid) {
        Ok(info) => info.pbi_status == libc::SZOMB,
        Err(error) if error.kind() == io::ErrorKind::NotFound => true,
        Err(error) => return Err(error),
    };
    // A successor may have answered the record read if the process was reaped
    // in between; its different start shows that.
    Ok(zombie || !still_started()?)
}

/// How many of `pid`'s children have exited but not been reaped. XNU lists a
/// zombie among its parent's children and still accepts a null signal for it,
/// but keeps no process record for it.
///
/// # Errors
///
/// Returns the underlying error when the children cannot be listed.
#[cfg(target_os = "macos")]
pub fn zombie_children_of(pid: u32) -> io::Result<usize> {
    Ok(imp::children(pid)?
        .into_iter()
        .filter(|&child| {
            matches!(imp::bsd_info(child), Err(error) if error.kind() == io::ErrorKind::NotFound)
                // SAFETY: a null signal only asks whether the pid is in use.
                && (unsafe { libc::kill(child as libc::pid_t, 0) } == 0
                    || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
        })
        .count())
}

/// Reports `NotFound` for the errno a vanished process answers.
fn vanished(error: io::Error) -> io::Error {
    if error.raw_os_error() == Some(libc::ESRCH) {
        io::Error::from(io::ErrorKind::NotFound)
    } else {
        error
    }
}

const HELD_FD_CACHE_CAPACITY: usize = 256;
type HeldFdKey = (u32, u64, u64);

fn held_fd_cache() -> &'static std::sync::Mutex<std::collections::VecDeque<(HeldFdKey, i32)>> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::VecDeque<(HeldFdKey, i32)>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(|| {
        std::sync::Mutex::new(std::collections::VecDeque::with_capacity(
            HELD_FD_CACHE_CAPACITY,
        ))
    })
}

fn lookup_held_fd(key: HeldFdKey) -> Option<i32> {
    let mut cache = held_fd_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let position = cache
        .iter()
        .position(|&(cached_key, _)| cached_key == key)?;
    let (_, fd) = cache.remove(position)?;
    cache.push_back((key, fd));
    Some(fd)
}

fn remember_held_fd(key: HeldFdKey, fd: i32) {
    let mut cache = held_fd_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(position) = cache.iter().position(|&(cached_key, _)| cached_key == key) {
        cache.remove(position);
    } else if cache.len() >= HELD_FD_CACHE_CAPACITY {
        cache.pop_front();
    }
    cache.push_back((key, fd));
}

fn forget_held_fd(key: HeldFdKey) {
    let mut cache = held_fd_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(position) = cache.iter().position(|&(cached_key, _)| cached_key == key) {
        cache.remove(position);
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use super::*;

    #[derive(Debug)]
    pub(super) struct Pin {
        pub(super) pidfd: OwnedFd,
    }

    impl Pin {
        /// A pidfd pins a zombie as well as a running process.
        pub(super) fn open(pid: u32) -> io::Result<Self> {
            // SAFETY: pidfd_open takes scalar arguments and returns a new
            // owned descriptor or -1 without writing through any pointer.
            let descriptor = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
            if descriptor < 0 {
                return Err(vanished(io::Error::last_os_error()));
            }
            // SAFETY: a successful pidfd_open returned a fresh descriptor.
            let pidfd = unsafe { OwnedFd::from_raw_fd(descriptor as libc::c_int) };
            Ok(Self { pidfd })
        }

        #[cfg(feature = "host")]
        pub(super) fn try_clone(&self) -> io::Result<Self> {
            Ok(Self {
                pidfd: self.pidfd.try_clone()?,
            })
        }

        /// The pidfd, which polls readable once its process exits.
        pub(super) fn descriptor(&self) -> &OwnedFd {
            &self.pidfd
        }

        /// `pidfd_send_signal`, which answers `ESRCH` only once the process
        /// is reaped: a zombie still takes, and ignores, a signal.
        fn send(&self, signal: libc::c_int) -> io::Result<bool> {
            // SAFETY: the pidfd is owned here, and a null siginfo with zero
            // flags is the documented kill(2)-equivalent form.
            let result = unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    self.pidfd.as_raw_fd(),
                    signal,
                    std::ptr::null::<libc::siginfo_t>(),
                    0,
                )
            };
            if result == -1 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() == Some(libc::ESRCH) {
                    return Ok(false);
                }
                return Err(error);
            }
            Ok(true)
        }

        pub(super) fn signal(&self, _pid: u32, signal: libc::c_int) -> io::Result<bool> {
            self.send(signal)
        }

        #[cfg(feature = "host")]
        pub(super) fn reaped(&self, _pid: u32) -> io::Result<bool> {
            self.send(0).map(|delivered| !delivered)
        }

        /// Whether the pidfd names an unreaped child of this process: waiting
        /// on anything else answers `ECHILD`. `WNOWAIT` leaves it unreaped.
        #[cfg(feature = "host")]
        pub(super) fn is_unreaped_child(&self, _pid: u32) -> io::Result<bool> {
            // SAFETY: an all-zero siginfo is a valid output record.
            let mut information: libc::siginfo_t = unsafe { std::mem::zeroed() };
            loop {
                // SAFETY: the pidfd is owned here and the record is writable.
                let result = unsafe {
                    libc::waitid(
                        libc::P_PIDFD,
                        self.pidfd.as_raw_fd() as libc::id_t,
                        &mut information,
                        libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                    )
                };
                if result == 0 {
                    return Ok(true);
                }
                let error = io::Error::last_os_error();
                match error.raw_os_error() {
                    Some(libc::EINTR) => {}
                    Some(libc::ECHILD) => return Ok(false),
                    _ => return Err(error),
                }
            }
        }

        pub(super) fn uid(&self, pid: u32) -> io::Result<u32> {
            Ok(fs::symlink_metadata(format!("/proc/{pid}"))?.uid())
        }

        pub(super) fn executable(&self, pid: u32) -> io::Result<PathBuf> {
            fs::read_link(format!("/proc/{pid}/exe"))
        }

        pub(super) fn holds_open(&self, pid: u32, expected: &Metadata) -> io::Result<bool> {
            let key = (pid, expected.dev(), expected.ino());
            if let Some(cached_fd) = lookup_held_fd(key)
                && fd_matches_metadata(pid, cached_fd, expected)
            {
                return Ok(true);
            }
            let dir_path = proc_fd_path(pid, None);
            let raw_fd = loop {
                // SAFETY: `dir_path` is NUL-terminated; `openat` returns a fresh
                // close-on-exec directory descriptor or -1.
                let descriptor = unsafe {
                    libc::openat(
                        libc::AT_FDCWD,
                        dir_path.as_ptr().cast(),
                        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
                    )
                };
                if descriptor >= 0 {
                    break descriptor;
                }
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    forget_held_fd(key);
                    return Err(error);
                }
            };
            // SAFETY: `raw_fd` is fresh and owned only here; on success
            // `fdopendir` takes ownership, and on failure we close it at once.
            let stream = unsafe { libc::fdopendir(raw_fd) };
            if stream.is_null() {
                let error = io::Error::last_os_error();
                // SAFETY: `fdopendir` failed, so `raw_fd` is still owned here.
                drop(unsafe { OwnedFd::from_raw_fd(raw_fd) });
                forget_held_fd(key);
                return Err(error);
            }
            let stream = DirectoryStream(stream);
            // SAFETY: `stream.0` is an open `DIR*` owned by `stream`.
            let dirfd = unsafe { libc::dirfd(stream.0) };
            loop {
                // SAFETY: `stream.0` is exclusively owned for this loop.
                let entry = unsafe { libc::readdir(stream.0) };
                if entry.is_null() {
                    break;
                }
                // SAFETY: `d_name` in a non-null `dirent` is NUL-terminated
                // until the next `readdir` on this stream. Project with
                // `&raw const` so no reference is formed past `d_reclen`.
                let name_ptr = unsafe { (&raw const (*entry).d_name).cast::<libc::c_char>() };
                let name = unsafe { std::ffi::CStr::from_ptr(name_ptr) }.to_bytes();
                if name == b"." || name == b".." {
                    continue;
                }
                let mut stat = std::mem::MaybeUninit::<libc::stat>::zeroed();
                // SAFETY: `dirfd` is open, `name_ptr` is NUL-terminated, and
                // `stat` is writable. Flag 0 follows `/proc/<pid>/fd/<n>`.
                if unsafe { libc::fstatat(dirfd, name_ptr, stat.as_mut_ptr(), 0) } != 0 {
                    continue;
                }
                // SAFETY: `fstatat` returned 0, initializing `stat`.
                let stat = unsafe { stat.assume_init() };
                if stat.st_dev == expected.dev() && stat.st_ino == expected.ino() {
                    if let Some(fd) = parse_fd_name(name) {
                        remember_held_fd(key, fd);
                    }
                    return Ok(true);
                }
            }
            forget_held_fd(key);
            Ok(false)
        }
    }

    struct DirectoryStream(*mut libc::DIR);

    impl Drop for DirectoryStream {
        fn drop(&mut self) {
            // SAFETY: `self.0` came from `fdopendir` and is closed once.
            unsafe { libc::closedir(self.0) };
        }
    }

    /// Formats `/proc/{pid}/fd` or `/proc/{pid}/fd/{fd}` as a NUL-terminated
    /// byte buffer on the stack without heap allocation.
    fn proc_fd_path(pid: u32, fd: Option<i32>) -> [u8; 48] {
        use std::io::Write as _;
        let mut buffer = [0_u8; 48];
        let mut cursor = io::Cursor::new(&mut buffer[..47]);
        let result = match fd {
            Some(fd) => write!(cursor, "/proc/{pid}/fd/{fd}"),
            None => write!(cursor, "/proc/{pid}/fd"),
        };
        debug_assert!(result.is_ok(), "proc fd path fits in 47 bytes");
        buffer
    }

    fn fd_matches_metadata(pid: u32, fd: i32, expected: &Metadata) -> bool {
        let path = proc_fd_path(pid, Some(fd));
        let mut stat = std::mem::MaybeUninit::<libc::stat>::zeroed();
        // SAFETY: `path` is NUL-terminated and `stat` is writable; flag 0
        // follows `/proc/<pid>/fd/<fd>` to the target inode.
        if unsafe { libc::fstatat(libc::AT_FDCWD, path.as_ptr().cast(), stat.as_mut_ptr(), 0) } != 0
        {
            return false;
        }
        // SAFETY: `fstatat` returned 0, initializing `stat`.
        let stat = unsafe { stat.assume_init() };
        stat.st_dev == expected.dev() && stat.st_ino == expected.ino()
    }

    fn parse_fd_name(name: &[u8]) -> Option<i32> {
        std::str::from_utf8(name)
            .ok()
            .and_then(|text| text.parse::<i32>().ok())
            .filter(|&fd| fd >= 0)
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::*;

    /// `PROC_PIDFDVNODEINFO` from `<sys/proc_info.h>`.
    const PROC_PIDFDVNODEINFO: libc::c_int = 1;

    /// `struct vnode_fdinfo` from `<sys/proc_info.h>`.
    #[repr(C)]
    struct VnodeFdInfo {
        pfi: crate::process::inspect::ProcFileInfo,
        pvi: libc::vnode_info,
    }

    /// The files behind `pid`'s descriptors (see `process::inspect`).
    #[cfg(feature = "host")]
    pub(super) fn open_files(pid: u32) -> io::Result<Vec<crate::process::inspect::OpenFile>> {
        crate::process::inspect::open_files(pid, usize::MAX).map_err(vanished)
    }

    /// When a process started, in `mach_absolute_time` ticks since boot, which
    /// together with its pid names it uniquely. Unlike the wall-clock start
    /// in `proc_bsdinfo`, it is readable for a zombie, cannot be moved by a
    /// clock change, and orders processes as Linux's start ticks do.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) struct Start(u64);

    #[derive(Debug)]
    pub(super) struct Pin {
        /// A kqueue holding one `EVFILT_PROC`/`NOTE_EXIT` registration, or, for
        /// a process pinned as a zombie, one triggered `EVFILT_USER` event.
        /// Nothing takes either off the queue, so it polls readable from the
        /// process's exit on.
        watch: OwnedFd,
        start: Start,
    }

    pub(super) fn bsd_info(pid: u32) -> io::Result<libc::proc_bsdinfo> {
        // SAFETY: all-zero bytes are a valid `proc_bsdinfo`.
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = libc::c_int::try_from(std::mem::size_of::<libc::proc_bsdinfo>())
            .expect("proc_bsdinfo fits c_int");
        // SAFETY: the buffer is writable and exactly `size` bytes.
        let written = unsafe {
            libc::proc_pidinfo(
                pid as libc::c_int,
                libc::PROC_PIDTBSDINFO,
                0,
                (&raw mut info).cast(),
                size,
            )
        };
        if written <= 0 {
            let error = io::Error::last_os_error();
            // A vanished process answers ESRCH, or nothing at all.
            return Err(match error.raw_os_error() {
                Some(0) | None => io::Error::from(io::ErrorKind::NotFound),
                _ => vanished(error),
            });
        }
        if written != size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the kernel returned a short process record",
            ));
        }
        Ok(info)
    }

    #[cfg(feature = "peer-scope")]
    pub(super) fn short_bsd_info(pid: u32) -> io::Result<libc::proc_bsdshortinfo> {
        // SAFETY: the output record contains only scalar fields and bytes.
        let mut info: libc::proc_bsdshortinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of_val(&info) as libc::c_int;
        // SAFETY: this flavor writes at most size bytes to the exact record.
        let written = unsafe {
            *libc::__error() = 0;
            libc::proc_pidinfo(
                pid as libc::c_int,
                libc::PROC_PIDT_SHORTBSDINFO,
                0,
                (&raw mut info).cast(),
                size,
            )
        };
        if written == size {
            return Ok(info);
        }
        if written <= 0 {
            let error = io::Error::last_os_error();
            return Err(if error.raw_os_error() == Some(0) {
                io::ErrorKind::NotFound.into()
            } else {
                vanished(error)
            });
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the kernel returned a short process record",
        ))
    }

    pub(super) fn start_of(pid: u32) -> io::Result<Start> {
        let pid =
            libc::c_int::try_from(pid).map_err(|_| io::Error::from(io::ErrorKind::NotFound))?;
        // SAFETY: all-zero bytes are a valid `rusage_info_v0`.
        let mut usage: libc::rusage_info_v0 = unsafe { std::mem::zeroed() };
        // SAFETY: the flavor names exactly the record the pointer addresses,
        // which lives for the call; the kernel only writes it.
        let status = unsafe {
            libc::proc_pid_rusage(
                pid,
                libc::RUSAGE_INFO_V0,
                (&raw mut usage).cast::<libc::rusage_info_t>(),
            )
        };
        if status != 0 {
            return Err(vanished(io::Error::last_os_error()));
        }
        Ok(Start(usage.ri_proc_start_abstime))
    }

    impl Start {
        pub(super) fn ticks(self) -> u64 {
            self.0
        }
    }

    /// Adds one registration to `queue`, reporting its own result.
    fn register(
        queue: &OwnedFd,
        ident: libc::uintptr_t,
        filter: i16,
        fflags: u32,
    ) -> io::Result<()> {
        let change = libc::kevent {
            ident,
            filter,
            flags: libc::EV_ADD | libc::EV_RECEIPT,
            fflags,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        // SAFETY: an all-zero `kevent` is a valid output record.
        let mut receipt: libc::kevent = unsafe { std::mem::zeroed() };
        // SAFETY: one input and one output record, both live for the call,
        // and a null timeout is not consulted for an EV_RECEIPT change.
        let count = unsafe {
            libc::kevent(
                queue.as_raw_fd(),
                &change,
                1,
                &mut receipt,
                1,
                std::ptr::null(),
            )
        };
        if count < 0 {
            return Err(io::Error::last_os_error());
        }
        // EV_RECEIPT reports the registration's own result in `data`.
        if count == 1 && receipt.flags & libc::EV_ERROR != 0 && receipt.data != 0 {
            return Err(io::Error::from_raw_os_error(receipt.data as i32));
        }
        Ok(())
    }

    /// The start of the process holding `pid`, which XNU just refused to
    /// watch, provided it is exiting or a zombie: such a process has given up
    /// its process record but keeps its start time until it is reaped. A pid
    /// held by a live process now names a successor, so the process meant is
    /// gone. Between giving up its record and becoming a zombie, an exiting
    /// process can briefly answer neither, so that moment is waited out.
    fn zombie_start(pid: u32) -> io::Result<Start> {
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        loop {
            match start_of(pid) {
                Ok(start) => {
                    return match bsd_info(pid) {
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {
                            // Still that process, read on both sides of the
                            // record check.
                            if start_of(pid)? == start {
                                Ok(start)
                            } else {
                                Err(io::Error::from(io::ErrorKind::NotFound))
                            }
                        }
                        Ok(_) => Err(io::Error::from(io::ErrorKind::NotFound)),
                        Err(error) => Err(error),
                    };
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    // SAFETY: a null signal only asks whether the pid is in use.
                    let in_use = unsafe { libc::kill(pid as libc::pid_t, 0) } == 0
                        || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
                    if !in_use || std::time::Instant::now() >= deadline {
                        return Err(error);
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// The pids of `pid`'s children, zombies included.
    pub(super) fn children(pid: u32) -> io::Result<Vec<u32>> {
        let mut capacity = 64;
        loop {
            let mut pids = vec![0 as libc::pid_t; capacity];
            let size = libc::c_int::try_from(pids.len() * std::mem::size_of::<libc::pid_t>())
                .map_err(|_| io::Error::other("too many child processes"))?;
            // SAFETY: errno is local to this thread. libproc reports an error
            // as zero children with errno set, so clear it before asking.
            // The buffer is writable and exactly `size` bytes.
            let count = unsafe {
                *libc::__error() = 0;
                libc::proc_listchildpids(pid as libc::pid_t, pids.as_mut_ptr().cast(), size)
            };
            if count == 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error().is_some_and(|errno| errno != 0) {
                    return Err(vanished(error));
                }
            }
            let count = usize::try_from(count).map_err(|_| vanished(io::Error::last_os_error()))?;
            // A full buffer may have been cut short; ask again with more room.
            if count < capacity {
                pids.truncate(count);
                return Ok(pids
                    .into_iter()
                    .filter_map(|pid| u32::try_from(pid).ok())
                    .collect());
            }
            capacity *= 4;
        }
    }

    /// A new kqueue, which no forked or exec'd process sees.
    fn queue() -> io::Result<OwnedFd> {
        // SAFETY: kqueue takes no arguments and returns a new owned
        // descriptor or -1.
        let queue = unsafe { libc::kqueue() };
        if queue < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a successful kqueue returned a fresh descriptor.
        let watch = unsafe { OwnedFd::from_raw_fd(queue) };
        // kqueue descriptors are not inherited across fork, but mark it
        // close-on-exec as well so no exec'd child sees it.
        crate::descriptor::set_close_on_exec(watch.as_fd())?;
        Ok(watch)
    }

    #[cfg(feature = "peer-scope")]
    pub(super) fn watch_exit(pid: u32) -> io::Result<OwnedFd> {
        let watch = queue()?;
        register(
            &watch,
            pid as libc::uintptr_t,
            libc::EVFILT_PROC,
            libc::NOTE_EXIT,
        )
        .map_err(vanished)?;
        Ok(watch)
    }

    /// Makes `queue` permanently ready, as a process's exit event would: a
    /// triggered user event stays queued until something receives it, and
    /// nothing ever does.
    fn latch(queue: &OwnedFd) -> io::Result<()> {
        register(queue, 0, libc::EVFILT_USER, libc::NOTE_TRIGGER)
    }

    impl Pin {
        pub(super) fn started_ticks(&self) -> u64 {
            self.start.ticks()
        }

        /// A pin of the process that started at `started` and is gone.
        #[cfg(feature = "host")]
        pub(super) fn gone(started: u64) -> io::Result<Self> {
            let watch = queue()?;
            latch(&watch)?;
            Ok(Self {
                watch,
                start: Start(started),
            })
        }

        pub(super) fn open(pid: u32) -> io::Result<Self> {
            Self::open_with_zombies(pid, true)
        }

        pub(super) fn open_with_zombies(pid: u32, allow_zombie: bool) -> io::Result<Self> {
            let watch = queue()?;
            // The registration binds to whichever process held the pid at that
            // instant. The start time read on both sides of it names that
            // process only if it is the same: a process alive at both reads
            // held the pid throughout. A different start means the pid changed
            // hands meanwhile, so the process meant is gone.
            let before = start_of(pid);
            match register(
                &watch,
                pid as libc::uintptr_t,
                libc::EVFILT_PROC,
                libc::NOTE_EXIT,
            ) {
                Ok(()) => {
                    let start = before?;
                    if start_of(pid)? != start {
                        return Err(io::Error::from(io::ErrorKind::NotFound));
                    }
                    Ok(Self { watch, start })
                }
                // XNU refuses to watch a process that is exiting or a zombie.
                Err(error) if error.raw_os_error() == Some(libc::ESRCH) && allow_zombie => {
                    let start = zombie_start(pid)?;
                    if before.is_ok_and(|before| before != start) {
                        return Err(io::Error::from(io::ErrorKind::NotFound));
                    }
                    latch(&watch)?;
                    Ok(Self { watch, start })
                }
                Err(error) => Err(vanished(error)),
            }
        }

        #[cfg(feature = "host")]
        pub(super) fn try_clone(&self) -> io::Result<Self> {
            let watch = self.watch.try_clone()?;
            Ok(Self {
                watch,
                start: self.start,
            })
        }

        /// The kqueue, which polls readable once its process exits.
        pub(super) fn descriptor(&self) -> &OwnedFd {
            &self.watch
        }

        pub(super) fn signal(&self, pid: u32, signal: libc::c_int) -> io::Result<bool> {
            if ready(self.watch.as_fd(), Duration::ZERO)? {
                return Ok(false);
            }
            // SAFETY: kill takes scalar arguments.
            if unsafe { libc::kill(pid as libc::pid_t, signal) } == -1 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() == Some(libc::ESRCH) {
                    return Ok(false);
                }
                return Err(error);
            }
            Ok(true)
        }

        /// A zombie keeps its start time until it is reaped, and no later
        /// process can start when it did.
        #[cfg(feature = "host")]
        pub(super) fn reaped(&self, pid: u32) -> io::Result<bool> {
            match start_of(pid) {
                Ok(start) => Ok(start != self.start),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
                Err(error) => Err(error),
            }
        }

        /// Whether `pid` names an unreaped child of this process: waiting on
        /// anything else answers `ECHILD`. `WNOWAIT` leaves it unreaped, and a
        /// stopped child, which Darwin reports here too, is still a child.
        #[cfg(feature = "host")]
        pub(super) fn is_unreaped_child(&self, pid: u32) -> io::Result<bool> {
            // SAFETY: an all-zero siginfo is a valid output record.
            let mut information: libc::siginfo_t = unsafe { std::mem::zeroed() };
            loop {
                // SAFETY: the record is writable and the call never reaps.
                let result = unsafe {
                    libc::waitid(
                        libc::P_PID,
                        pid as libc::id_t,
                        &mut information,
                        libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                    )
                };
                if result == 0 {
                    return Ok(true);
                }
                let error = io::Error::last_os_error();
                match error.raw_os_error() {
                    Some(libc::EINTR) => {}
                    Some(libc::ECHILD) => return Ok(false),
                    _ => return Err(error),
                }
            }
        }

        pub(super) fn uid(&self, pid: u32) -> io::Result<u32> {
            // The caller proves the record still describes the pinned process.
            bsd_info(pid).map(|info| info.pbi_uid)
        }

        pub(super) fn executable(&self, pid: u32) -> io::Result<PathBuf> {
            use std::os::unix::ffi::OsStringExt;
            let mut buffer = vec![0_u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
            // SAFETY: the buffer is writable and exactly as long as declared.
            let written = unsafe {
                libc::proc_pidpath(
                    pid as libc::c_int,
                    buffer.as_mut_ptr().cast(),
                    buffer.len() as u32,
                )
            };
            if written <= 0 {
                return Err(vanished(io::Error::last_os_error()));
            }
            buffer.truncate(written as usize);
            Ok(PathBuf::from(std::ffi::OsString::from_vec(buffer)))
        }

        pub(super) fn holds_open(&self, pid: u32, expected: &Metadata) -> io::Result<bool> {
            let key = (pid, expected.dev(), expected.ino());
            if let Some(cached_fd) = lookup_held_fd(key)
                && vnode_identity(pid, cached_fd).is_ok_and(|(device, inode)| {
                    device == expected.dev() && inode == expected.ino()
                })
            {
                return Ok(true);
            }
            let descriptors = match crate::process::inspect::descriptors(pid) {
                Ok(descriptors) => descriptors,
                Err(error) => {
                    forget_held_fd(key);
                    return Err(error);
                }
            };
            for descriptor in descriptors
                .iter()
                .filter(|descriptor| descriptor.proc_fdtype == libc::PROX_FDTYPE_VNODE as u32)
            {
                if vnode_identity(pid, descriptor.proc_fd).is_ok_and(|(device, inode)| {
                    device == expected.dev() && inode == expected.ino()
                }) {
                    remember_held_fd(key, descriptor.proc_fd);
                    return Ok(true);
                }
            }
            forget_held_fd(key);
            Ok(false)
        }
    }

    /// The (device, inode) of the vnode behind `pid`'s descriptor `fd`.
    fn vnode_identity(pid: u32, fd: i32) -> io::Result<(u64, u64)> {
        // SAFETY: all-zero bytes are a valid `vnode_fdinfo`.
        let mut info: VnodeFdInfo = unsafe { std::mem::zeroed() };
        let size = libc::c_int::try_from(std::mem::size_of::<VnodeFdInfo>())
            .expect("vnode_fdinfo fits c_int");
        // SAFETY: the buffer is writable and exactly `size` bytes.
        let written = unsafe {
            libc::proc_pidfdinfo(
                pid as libc::c_int,
                fd,
                PROC_PIDFDVNODEINFO,
                (&raw mut info).cast(),
                size,
            )
        };
        if written != size {
            return Err(io::Error::last_os_error());
        }
        // `vst_dev` is the same `dev_t` `stat` reports, widened as
        // `MetadataExt::dev` widens it.
        let stat = &info.pvi.vi_stat;
        Ok((stat.vst_dev as i32 as u64, stat.vst_ino))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{process::Command, time::Duration};

    /// A child that holds `held` open on descriptor 9 until it is signalled.
    fn holder(held: &std::path::Path) -> std::process::Child {
        Command::new("/bin/sh")
            .arg("-c")
            .arg("exec 9<\"$1\"; exec sleep 30")
            .arg("sh")
            .arg(held)
            .spawn()
            .unwrap()
    }

    /// Waits until the child has replaced its shell with `sleep`, so its
    /// descriptors are the ones the test set up.
    fn settled(process: &PinnedProcess) {
        for _ in 0..200 {
            if process
                .executable()
                .is_ok_and(|path| path.file_name().is_some_and(|name| name == "sleep"))
            {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("the holder never started sleeping");
    }

    #[test]
    fn a_pin_answers_for_its_process_until_it_exits_and_never_after() {
        let directory = tempfile::tempdir().unwrap();
        let held = directory.path().join("held");
        let other = directory.path().join("other");
        std::fs::write(&held, b"").unwrap();
        std::fs::write(&other, b"").unwrap();
        let mut child = holder(&held);
        let process = PinnedProcess::open(child.id()).unwrap();
        settled(&process);

        // SAFETY: geteuid has no preconditions.
        assert_eq!(process.uid().unwrap(), unsafe { libc::geteuid() });
        assert!(
            process
                .holds_open(&std::fs::metadata(&held).unwrap())
                .unwrap()
        );
        assert!(
            !process
                .holds_open(&std::fs::metadata(&other).unwrap())
                .unwrap()
        );
        assert!(!process.exited().unwrap());

        assert!(!process.wait_for_exit(Duration::from_millis(20)).unwrap());
        assert!(process.signal(libc::SIGTERM).unwrap());
        // A child is a zombie until reaped, and a zombie has exited.
        assert!(process.wait_for_exit(Duration::from_secs(10)).unwrap());
        child.wait().unwrap();
        assert!(process.exited().unwrap());
        assert!(process.exited().unwrap(), "an exit is remembered");
        assert!(!process.signal(libc::SIGTERM).unwrap());
        for answer in [
            process.uid().map(drop),
            process.executable().map(drop),
            process
                .holds_open(&std::fs::metadata(&held).unwrap())
                .map(drop),
        ] {
            assert_eq!(answer.unwrap_err().kind(), io::ErrorKind::NotFound);
        }
    }

    #[test]
    fn an_exited_process_cannot_be_pinned() {
        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg("exit 0")
            .spawn()
            .unwrap();
        let pid = child.id();
        // Unreaped, it is a zombie: either refused or pinned as exited.
        std::thread::sleep(Duration::from_millis(100));
        match PinnedProcess::open(pid) {
            Ok(process) => assert!(process.exited().unwrap()),
            Err(error) => assert_eq!(error.kind(), io::ErrorKind::NotFound),
        }
        child.wait().unwrap();
        assert_eq!(
            PinnedProcess::open(pid).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        for reserved in [0, 1] {
            assert_eq!(
                PinnedProcess::open(reserved).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
    }

    /// A zombie keeps the start it had while it ran, as Linux's `/proc` entry
    /// does, so a recorded identity still names it until its parent reaps it,
    /// and a process started later reads a later start.
    #[test]
    #[cfg(target_os = "macos")]
    fn start_ticks_name_a_process_until_it_is_reaped() {
        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg("read line")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id();
        let running = started_ticks_of(pid).unwrap();
        // Pinned before its input closes, since it may exit at once after.
        let process = PinnedProcess::open(pid).unwrap();
        assert_eq!(process.started_ticks(), running);
        drop(child.stdin.take());
        assert!(process.wait_for_exit(Duration::from_secs(10)).unwrap());
        // The exit event can precede the zombie; waiting without reaping
        // returns only once it is one.
        // SAFETY: an all-zero `siginfo_t` is a valid output record.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: the child is ours and unreaped; WNOWAIT leaves it so.
        let waited = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        assert_eq!(waited, 0, "{}", io::Error::last_os_error());
        assert_eq!(started_ticks_of(pid).unwrap(), running, "the zombie");
        child.wait().unwrap();
        assert_eq!(
            started_ticks_of(pid).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        let mut later = Command::new("/bin/sh")
            .arg("-c")
            .arg("exit 0")
            .spawn()
            .unwrap();
        assert!(started_ticks_of(later.id()).unwrap() > running);
        later.wait().unwrap();
    }

    #[test]
    fn peer_credentials_name_the_connecting_process() {
        let (ours, _theirs) = UnixStream::pair().unwrap();
        assert_eq!(
            peer_credentials(&ours).unwrap(),
            PeerCredentials {
                // SAFETY: geteuid has no preconditions.
                uid: unsafe { libc::geteuid() },
                pid: std::process::id(),
            }
        );
    }

    #[cfg(feature = "host")]
    #[test]
    fn a_handed_socketpair_end_names_the_peer_its_platform_promises() {
        use std::{io::Read, os::unix::process::CommandExt};
        let (mut ours, theirs) = UnixStream::pair().unwrap();
        let handed = theirs.as_raw_fd();
        let mut command = Command::new("/bin/sh");
        command.arg("-c").arg("printf z >&3; exec sleep 30");
        // SAFETY: dup2 is async-signal-safe, and `handed` stays open in the
        // parent until spawn returns.
        unsafe {
            command.pre_exec(move || {
                if libc::dup2(handed, 3) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command.spawn().unwrap();
        drop(theirs);
        let mut byte = [0];
        ours.read_exact(&mut byte).unwrap();
        assert_eq!(
            peer_credentials(&ours).unwrap().pid,
            handed_end_peer(std::process::id(), child.id())
        );
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[cfg(feature = "host")]
    fn readable(descriptor: BorrowedFd<'_>) -> bool {
        ready(descriptor, Duration::ZERO).unwrap()
    }

    /// Exit readiness is level-triggered and permanent, as a pidfd's is: every
    /// later poll, of the pin or of a clone, reports the exit, however often
    /// the exit is asked about meanwhile.
    #[cfg(feature = "host")]
    #[test]
    fn exit_readiness_stays_readable_after_exit_for_every_clone() {
        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg("read line")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let process = PinnedProcess::open(child.id()).unwrap();
        let clone = process.try_clone().unwrap();
        assert!(!readable(process.exit_readiness()));
        assert!(!readable(clone.exit_readiness()));
        drop(child.stdin.take());
        assert!(process.wait_for_exit(Duration::from_secs(10)).unwrap());
        for _ in 0..4 {
            assert!(process.exited().unwrap());
            assert!(readable(process.exit_readiness()));
            assert!(readable(clone.exit_readiness()));
        }
        child.wait().unwrap();
        assert!(readable(process.exit_readiness()), "reaping keeps it ready");
        assert!(process.reaped().unwrap() && clone.reaped().unwrap());
        assert!(!clone.signal(libc::SIGTERM).unwrap());
    }

    /// A zombie can be pinned as exited, keeps its identity until it is
    /// reaped, and is gone once it is; a plain open refuses it.
    #[cfg(feature = "host")]
    #[test]
    fn an_unreaped_zombie_pins_as_exited_until_it_is_reaped() {
        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg("exit 3")
            .spawn()
            .unwrap();
        let pid = child.id();
        // SAFETY: an all-zero siginfo is a valid output record.
        let mut information: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: the test owns this unreaped child; WNOWAIT keeps it so.
        let waited = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut information,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        assert_eq!(waited, 0, "{}", io::Error::last_os_error());
        let zombie = PinnedProcess::open_unreaped(pid).unwrap();
        assert!(zombie.exited().unwrap());
        assert!(readable(zombie.exit_readiness()));
        assert!(!zombie.reaped().unwrap(), "a zombie is not yet reaped");
        assert_eq!(
            PinnedProcess::open(pid).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        let child_pin = PinnedChild::of(&child).unwrap();
        assert_eq!(
            child_pin
                .exit_status(libc::WEXITED | libc::WNOHANG | libc::WNOWAIT)
                .unwrap()
                .and_then(|status| status.code()),
            Some(3)
        );
        assert_eq!(child.wait().unwrap().code(), Some(3));
        assert!(zombie.reaped().unwrap() && child_pin.process().reaped().unwrap());
        assert!(!zombie.signal(libc::SIGKILL).unwrap());
        assert!(!child_pin.signal(libc::SIGKILL).unwrap());
        assert!(readable(child_pin.exit_readiness()));
    }

    /// Only this process's own unreaped children pin as children: not its
    /// grandchildren, which a double fork and `setsid` hand to the system,
    /// and not a child already reaped. The grandchild still pins as a
    /// process, and its pin signals it and no other.
    #[cfg(feature = "host")]
    #[test]
    fn only_an_unreaped_child_pins_as_a_child_and_an_orphan_pins_as_a_process() {
        #[cfg(target_os = "linux")]
        {
            let mut subreaper: libc::c_int = 0;
            // SAFETY: the call writes one c_int through the live pointer.
            let read = unsafe { libc::prctl(libc::PR_GET_CHILD_SUBREAPER, &raw mut subreaper) };
            if read != 0 || subreaper != 0 {
                // Another test made this process a subreaper, so the orphan
                // would be adopted back as this process's own child.
                eprintln!("skipped: this test process is a subreaper");
                return;
            }
        }
        let directory = tempfile::tempdir().unwrap();
        let recorded = directory.path().join("orphan");
        // The intermediate shell exits at once, so the orphan is reparented.
        let status = Command::new("/bin/sh")
            .arg("-c")
            .arg(r#"(trap '' HUP; exec /bin/sleep 30) </dev/null >/dev/null 2>&1 & echo $! > "$1.tmp"; mv "$1.tmp" "$1""#)
            .arg("sh")
            .arg(&recorded)
            .status()
            .unwrap();
        assert!(status.success());
        let orphan: u32 = std::fs::read_to_string(&recorded)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(
            PinnedChild::of_pid(orphan).unwrap_err().raw_os_error(),
            Some(libc::ECHILD)
        );
        let process = PinnedProcess::open(orphan).unwrap();
        assert!(!process.exited().unwrap());
        assert!(process.signal(libc::SIGKILL).unwrap());
        assert!(process.wait_for_exit(Duration::from_secs(10)).unwrap());
        // Its new parent reaps it on its own schedule.
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        while !process.reaped().unwrap() {
            assert!(
                std::time::Instant::now() < deadline,
                "the orphan was never reaped"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!process.signal(libc::SIGKILL).unwrap());

        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg("exit 0")
            .spawn()
            .unwrap();
        child.wait().unwrap();
        // Its pid is free, or names some later process that is no child.
        let refused = PinnedChild::of(&child).unwrap_err();
        assert!(
            refused.kind() == io::ErrorKind::NotFound
                || refused.raw_os_error() == Some(libc::ECHILD),
            "{refused}"
        );
    }

    /// A child's pin signals exactly the child while it runs, and a stopped
    /// child has not exited.
    #[cfg(feature = "host")]
    #[test]
    fn a_child_pin_signals_its_running_child_and_reports_its_status() {
        let mut child = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let pin = PinnedChild::of(&child).unwrap();
        assert_eq!(pin.pid(), child.id());
        assert!(pin.signal(libc::SIGSTOP).unwrap());
        assert!(
            pin.exit_status(libc::WEXITED | libc::WNOHANG | libc::WNOWAIT)
                .unwrap()
                .is_none()
        );
        assert!(
            !pin.process()
                .wait_for_exit(Duration::from_millis(50))
                .unwrap()
        );
        assert!(pin.signal(libc::SIGKILL).unwrap());
        let status = pin
            .exit_status(libc::WEXITED | libc::WNOWAIT)
            .unwrap()
            .unwrap();
        assert_eq!(
            std::os::unix::process::ExitStatusExt::signal(&status),
            Some(libc::SIGKILL)
        );
        assert!(pin.exited().unwrap());
        assert!(
            std::os::unix::process::ExitStatusExt::signal(&child.wait().unwrap())
                == Some(libc::SIGKILL)
        );
    }

    /// A recorded start time pins the process that started then and nothing
    /// else: any other start yields a pin that is gone and signals nothing.
    #[cfg(all(target_os = "macos", feature = "host"))]
    #[test]
    fn a_recorded_start_pins_only_the_process_that_started_then() {
        let mut child = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let started = PinnedProcess::open(child.id()).unwrap().started_ticks();
        let exact = PinnedProcess::open_started(child.id(), started).unwrap();
        assert!(!exact.exited().unwrap() && !exact.reaped().unwrap());
        let other = PinnedProcess::open_started(child.id(), started + 1).unwrap();
        assert!(other.exited().unwrap() && other.reaped().unwrap());
        assert!(!other.signal(libc::SIGKILL).unwrap());
        assert!(!exact.exited().unwrap(), "the other pin signalled nothing");
        assert!(exact.signal(libc::SIGKILL).unwrap());
        child.wait().unwrap();
        let gone = PinnedProcess::open_started(child.id(), started).unwrap();
        assert!(gone.exited().unwrap() && gone.reaped().unwrap());
        assert!(!gone.signal(libc::SIGKILL).unwrap());
    }

    /// A peer that has closed keeps its uid, which a check after its reply
    /// relies on. Darwin may stop reporting its PID.
    #[cfg(feature = "host")]
    #[test]
    fn a_closed_peer_keeps_its_uid() {
        let (ours, theirs) = UnixStream::pair().unwrap();
        drop(theirs);
        // SAFETY: geteuid has no preconditions.
        assert_eq!(peer_uid(&ours).unwrap(), unsafe { libc::geteuid() });
        #[cfg(target_os = "macos")]
        match peer_credentials(&ours) {
            Ok(peer) => assert_eq!(peer.pid, std::process::id()),
            Err(error) => assert_eq!(error.raw_os_error(), Some(libc::ENOTCONN)),
        }
    }

    /// The pinned process's arguments read as Linux's `/proc/<pid>/cmdline`
    /// holds them, and its open files with the access each was opened for.
    #[cfg(all(target_os = "macos", feature = "host"))]
    #[test]
    fn a_pinned_process_reports_its_arguments_and_open_files() {
        let directory = tempfile::tempdir().unwrap();
        let written = directory.path().join("written");
        let read = directory.path().join("read");
        std::fs::write(&read, b"").unwrap();
        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg("exec 8>\"$1\" 9<\"$2\"; exec sleep 30")
            .arg("sh")
            .arg(&written)
            .arg(&read)
            .spawn()
            .unwrap();
        let process = PinnedProcess::open(child.id()).unwrap();
        settled(&process);
        assert_eq!(process.command_line().unwrap(), b"sleep\x0030\x00");
        let files = process.open_files().unwrap();
        let find = |path: &std::path::Path| {
            let expected = std::fs::metadata(path).unwrap();
            files
                .iter()
                .find(|file| file.device == expected.dev() && file.inode == expected.ino())
                .cloned()
                .unwrap_or_else(|| panic!("{} is not among {files:?}", path.display()))
        };
        let (written_file, read_file) = (find(&written), find(&read));
        assert!(written_file.writable && !read_file.writable);
        assert_eq!(
            written_file.path.file_name(),
            Some(std::ffi::OsStr::new("written"))
        );
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(
            process.command_line().unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    fn holds_open_caches_hint_updates_on_move_invalidates_on_reassignment_and_rejects_exited() {
        use std::io::{BufRead, BufReader, Write};
        use std::process::Stdio;

        let directory = tempfile::tempdir().unwrap();
        let held = directory.path().join("held");
        let other = directory.path().join("other");
        std::fs::write(&held, b"a").unwrap();
        std::fs::write(&other, b"b").unwrap();
        let held_meta = std::fs::metadata(&held).unwrap();
        let other_meta = std::fs::metadata(&other).unwrap();

        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg(
                "exec 9<\"$1\"; printf '1\\n'; read _; \
                 exec 8<&9 9>&-; printf '2\\n'; read _; \
                 exec 8<\"$2\"; printf '3\\n'; read _",
            )
            .arg("sh")
            .arg(&held)
            .arg(&other)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id();
        let process = PinnedProcess::open(pid).unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();

        // Phase 1: `held` is open on fd 9 -> populates cache and hits on repeat.
        stdout.read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "1");
        let held_key = (pid, held_meta.dev(), held_meta.ino());
        let other_key = (pid, other_meta.dev(), other_meta.ino());
        assert!(process.holds_open(&held_meta).unwrap());
        assert_eq!(lookup_held_fd(held_key), Some(9));
        assert!(process.holds_open(&held_meta).unwrap());
        assert_eq!(lookup_held_fd(held_key), Some(9));

        // Phase 2: `held` moves from fd 9 to fd 8 -> stale hint misses, scan
        // finds fd 8 and updates the cached hint.
        stdin.write_all(b"\n").unwrap();
        stdin.flush().unwrap();
        line.clear();
        stdout.read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "2");
        assert!(process.holds_open(&held_meta).unwrap());
        assert_eq!(lookup_held_fd(held_key), Some(8));

        // Phase 3: fd 8 is reassigned to `other` -> `held` returns false and
        // clears its hint; `other` returns true and caches fd 8.
        stdin.write_all(b"\n").unwrap();
        stdin.flush().unwrap();
        line.clear();
        stdout.read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "3");
        assert!(!process.holds_open(&held_meta).unwrap());
        assert_eq!(lookup_held_fd(held_key), None);
        assert!(process.holds_open(&other_meta).unwrap());
        assert_eq!(lookup_held_fd(other_key), Some(8));

        // Phase 4: once the child exits, `while_running` returns NotFound even
        // though `other_key` was cached at fd 8.
        drop(stdin);
        assert!(process.wait_for_exit(Duration::from_secs(10)).unwrap());
        child.wait().unwrap();
        assert_eq!(
            process.holds_open(&other_meta).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    fn ready_and_exited_retry_eintr_on_signal_delivery() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        };

        const CHILD: &str = "CAGENTS_TEST_PINNED_PROCESS_EINTR";
        if std::env::var_os(CHILD).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "pinned_process::tests::ready_and_exited_retry_eintr_on_signal_delivery",
                    "--test-threads=1",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "child test failed ({}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
                output.status
            );
            return;
        }

        static HITS: AtomicUsize = AtomicUsize::new(0);
        extern "C" fn record_signal(_: libc::c_int) {
            HITS.fetch_add(1, Ordering::Relaxed);
        }

        struct TargetThread(libc::pthread_t);
        // SAFETY: `pthread_t` is passed to `pthread_kill` while `Guard` keeps
        // this thread alive until the sender thread has been joined.
        unsafe impl Send for TargetThread {}

        struct Guard {
            stop: Arc<AtomicBool>,
            sender: Option<std::thread::JoinHandle<()>>,
            child: std::process::Child,
        }

        impl Drop for Guard {
            fn drop(&mut self) {
                self.stop.store(true, Ordering::Relaxed);
                if let Some(sender) = self.sender.take() {
                    let _ = sender.join();
                }
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }

        // SAFETY: async-signal-safe handler writing one atomic counter, and
        // unblocking SIGUSR1 on this thread so thread-directed signals arrive.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            libc::sigemptyset(&mut action.sa_mask);
            action.sa_sigaction = record_signal as *const () as libc::sighandler_t;
            assert_eq!(
                libc::sigaction(libc::SIGUSR1, &action, std::ptr::null_mut()),
                0
            );
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, libc::SIGUSR1);
            assert_eq!(
                libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut()),
                0
            );
        }

        let child = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let process = PinnedProcess::open(child.id()).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_sender = Arc::clone(&stop);
        let started = Arc::new(std::sync::Barrier::new(2));
        let started_sender = Arc::clone(&started);
        // SAFETY: returns this thread's own pthread identifier.
        let target = TargetThread(unsafe { libc::pthread_self() });
        let sender = std::thread::spawn(move || {
            started_sender.wait();
            while !stop_sender.load(Ordering::Relaxed) {
                // SAFETY: `Guard::drop` joins this thread before `target` exits.
                unsafe { libc::pthread_kill(target.0, libc::SIGUSR1) };
                std::thread::sleep(Duration::from_millis(2));
            }
        });
        let _guard = Guard {
            stop,
            sender: Some(sender),
            child,
        };

        started.wait();
        let before = HITS.load(Ordering::Relaxed);
        assert!(!ready(process.exit_readiness(), Duration::from_millis(60)).unwrap());
        assert!(
            HITS.load(Ordering::Relaxed) > before,
            "expected SIGUSR1 delivery during ready()"
        );
        for _ in 0..20 {
            assert!(!process.exited().unwrap());
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}
