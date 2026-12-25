#[cfg(feature = "host")]
pub mod adopted_orphans;
#[cfg(feature = "host")]
pub mod child_events;
#[cfg(feature = "host")]
pub mod child_reaper;
#[cfg(all(feature = "host", target_os = "macos"))]
pub mod descendants;
#[cfg(feature = "host")]
pub use crate::peer_confinement::{Confinement, ConfinementReason, socket_peer_confinement};
/// The exact-process pin the daemon waits on and signals, which no process
/// that later takes its pid can stand in for.
pub use crate::pinned_process::PinnedProcess;
/// What the kernel reports for the other end of a local socket.
pub use crate::pinned_process::{PeerCredentials, peer_credentials};
#[cfg(any(feature = "host", feature = "ui"))]
pub mod codex_temp;
#[cfg(target_os = "linux")]
pub mod for_good;
pub mod holder_registry;
#[cfg(feature = "host")]
pub mod hosted_work;
pub mod hosting;
pub mod lease_handoff;
#[cfg(feature = "host")]
pub mod lost_processes;
#[cfg(feature = "host")]
pub mod owned_children;
#[cfg(feature = "host")]
mod peer_scope;
#[cfg(all(feature = "host", target_os = "linux"))]
pub use peer_scope::{HostedAncestry, hosted_ancestry};
#[cfg(feature = "host")]
pub use peer_scope::{peer_process, peer_requires_session_authority};
#[cfg(feature = "host")]
pub mod process_scope;
pub mod restart;
#[doc(hidden)]
pub mod standby;
#[cfg(feature = "host")]
pub mod supervision;

use std::{
    env,
    ffi::c_int,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Seek, SeekFrom},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
};

#[cfg(feature = "host")]
use std::{
    io::{Read, Write},
    os::unix::net::{UnixListener, UnixStream},
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, AtomicI32, Ordering},
    },
    time::Instant,
};

use serde::Deserialize;
#[cfg(any(
    feature = "host",
    feature = "test-support",
    all(test, target_os = "macos")
))]
use serde::Serialize;
use thiserror::Error;

use crate::model::{BootId, DaemonTurn, HostSessionProof};
pub use crate::user_runtime::current_uid;
use crate::{instance, terminal_ipc::SOCKET_FILE_NAME};

/// How the daemon exits when only a newer release can use the saved projects and
/// chats. Its reason goes to a standard error nobody reads.
pub const NEWER_STORE_EXIT: u8 = 3;
/// The process that starts the daemon again when it ends unasked, as its name
/// and its first argument. Tools find the daemon by its process name, so this
/// has another one. It stays the same in every version, since an update finds
/// the supervisor of an older or newer one by it.
pub const SUPERVISOR_NAME: &std::ffi::CStr = c"cagents-keeper";

const PRIVATE_DIRECTORY_MODE: u32 = 0o700;
const PRIVATE_FILE_MODE: u32 = 0o600;
const O_NOFOLLOW: c_int = libc::O_NOFOLLOW;
// Validate the opened descriptor without blocking on an invalid special file.
const LOCK_OPEN_FLAGS: c_int = O_NOFOLLOW | libc::O_NONBLOCK;
#[cfg(feature = "host")]
const POLL_FOREVER: c_int = -1;

#[cfg(feature = "host")]
static TERMINATION_REQUESTED: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "host")]
static TERMINATION_EDGE: AtomicBool = AtomicBool::new(false);

/// The daemon's wakeup pipe. It is created once and never dropped, because the
/// signal handler writes to its sending descriptor: that descriptor must never
/// be closed, and its number must never be recycled by an unrelated `open`.
#[cfg(feature = "host")]
static WAKEUP: LazyLock<io::Result<Wakeup>> = LazyLock::new(Wakeup::create);
/// The sending descriptor of [`WAKEUP`], readable from a signal handler, which
/// must touch nothing but lock-free atomics.
#[cfg(feature = "host")]
static WAKEUP_FD: AtomicI32 = AtomicI32::new(-1);

#[cfg(feature = "host")]
/// A socket pair used purely as a wakeup channel: any byte written to `writer`
/// interrupts a [`wait_for_activity_until`] blocked on `reader`.
pub struct Wakeup {
    reader: UnixStream,
    writer: UnixStream,
}

#[cfg(feature = "host")]
impl Wakeup {
    fn create() -> io::Result<Self> {
        let channel = Self::channel()?;
        // Only the never-dropped static publishes a signal-handler descriptor.
        WAKEUP_FD.store(channel.writer.as_raw_fd(), Ordering::Release);
        Ok(channel)
    }

    fn channel() -> io::Result<Self> {
        let (reader, writer) = UnixStream::pair()?;
        reader.set_nonblocking(true)?;
        // A full pipe is itself a pending wakeup, so no writer may block on one.
        writer.set_nonblocking(true)?;
        Ok(Self { reader, writer })
    }

    fn wake(&self) {
        let mut writer = &self.writer;
        let _ = writer.write(&[0]);
    }

    /// Empties the pipe, so a burst of wakeups leaves no readable byte behind to
    /// spin the accept loop.
    fn drain(&self) {
        let mut reader = &self.reader;
        let mut buffer = [0_u8; 64];
        while matches!(reader.read(&mut buffer), Ok(read) if read > 0) {}
    }
}

#[cfg(feature = "host")]
fn wakeup() -> io::Result<&'static Wakeup> {
    // `io::Error` is not `Clone`, so the stored failure is reproduced rather
    // than handed out; kind and message are what callers report.
    WAKEUP
        .as_ref()
        .map_err(|error| io::Error::new(error.kind(), error.to_string()))
}

/// Interrupts a blocking [`wait_for_activity_until`] from any thread. Losing a byte to
/// a full pipe is harmless, because a full pipe is a pending wakeup.
#[cfg(feature = "host")]
pub fn wake() {
    if let Ok(wakeup) = &*WAKEUP {
        wakeup.wake();
    }
}

/// Blocks until `listener` has a connection pending or something calls [`wake`].
/// There is no timeout: an idle daemon causes no wakeups at all.
#[cfg(all(any(test, feature = "test-support"), feature = "host"))]
pub fn wait_for_activity(listener: &UnixListener) -> io::Result<()> {
    wait_for_activity_with(listener, wakeup()?)
}

/// Wait for ordinary activity, an absolute lifecycle deadline, or the exact
/// original holder descriptors retained by a pending retirement. No periodic
/// timer is armed; callers revalidate ownership after every returned edge.
#[cfg(feature = "host")]
pub fn wait_for_activity_until(
    listener: &UnixListener,
    deadline: Option<Instant>,
    holders: &[Arc<PinnedProcess>],
) -> io::Result<()> {
    wait_for_activity_until_with(Some(listener), wakeup()?, deadline, holders)
}

/// Wait for progress while a failed listener is between recovery attempts.
#[cfg(feature = "host")]
pub fn wait_for_wake_until(deadline: Instant, holders: &[Arc<PinnedProcess>]) -> io::Result<()> {
    wait_for_activity_until_with(None, wakeup()?, Some(deadline), holders)
}

#[cfg(all(any(test, feature = "test-support"), feature = "host"))]
pub fn wait_for_activity_with(listener: &UnixListener, wakeup: &Wakeup) -> io::Result<()> {
    wait_for_activity_until_with(Some(listener), wakeup, None, &[])
}

#[cfg(feature = "host")]
fn wait_for_activity_until_with(
    listener: Option<&UnixListener>,
    wakeup: &Wakeup,
    deadline: Option<Instant>,
    holders: &[Arc<PinnedProcess>],
) -> io::Result<()> {
    let mut fds = vec![libc::pollfd {
        fd: wakeup.reader.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    }];
    if let Some(listener) = listener {
        fds.push(libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
    }
    fds.extend(holders.iter().map(|holder| libc::pollfd {
        fd: holder.exit_readiness().as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    }));
    let timeout = deadline.map_or(POLL_FOREVER, |deadline| {
        deadline
            .saturating_duration_since(Instant::now())
            .as_nanos()
            .div_ceil(1_000_000)
            .min(c_int::MAX as u128) as c_int
    });
    // SAFETY: every entry is initialized, and the listener, wake channel and
    // borrowed Arc-held original pins all outlive this single poll call.
    // Rounding upward avoids an early submillisecond deadline/spinning loop.
    let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
    if ready < 0 {
        let error = io::Error::last_os_error();
        // A signal handler ran. The caller re-reads the termination flag, so an
        // interrupted wait is a wakeup rather than a failure.
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    } else if fds[0].revents != 0 {
        wakeup.drain();
    }
    Ok(())
}

#[derive(Debug, Error)]
pub enum PlatformError {
    #[error("XDG_RUNTIME_DIR is not set to an absolute path")]
    MissingRuntimeDirectory,
    #[error("runtime path {path:?} is not owned by the current user")]
    WrongRuntimeOwner { path: PathBuf },
    #[error("runtime path {path:?} is not a real directory")]
    UnsafeRuntimeDirectory { path: PathBuf },
    #[error("daemon lock path {path:?} is not a regular file")]
    UnsafeLockPath { path: PathBuf },
    #[error("daemon lock path {path:?} has {links} filesystem links; expected exactly one")]
    UnsafeLockLinkCount { path: PathBuf, links: u64 },
    #[error("another cagents daemon owns {path:?}")]
    AlreadyRunning { path: PathBuf },
    #[error("refusing to replace non-socket runtime path {path:?}")]
    UnsafeSocketPath { path: PathBuf },
    #[error("failed to prepare cagents daemon runtime: {0}")]
    Io(#[from] io::Error),
    #[error("failed to process cagents daemon lock metadata: {0}")]
    LockMetadata(#[from] serde_json::Error),
}

#[derive(Clone, Debug)]
pub struct RuntimePaths {
    pub directory: PathBuf,
    pub socket: PathBuf,
    pub lock: PathBuf,
}

impl RuntimePaths {
    pub fn discover() -> Result<Self, PlatformError> {
        let base = instance::runtime_base()?.ok_or(PlatformError::MissingRuntimeDirectory)?;
        let directory = base.join(instance::runtime_subdirectory());
        Ok(Self {
            socket: directory.join(SOCKET_FILE_NAME),
            lock: instance::daemon_lock_in(&base),
            directory,
        })
    }

    /// Whether no daemon has served here yet. The lock and the identity in it
    /// outlive every daemon, but not the runtime directory, which goes at a
    /// reboot and may go as its person logs out. Whoever starts a daemon can
    /// have made the lock before it.
    pub fn is_unserved(&self) -> bool {
        match fs::symlink_metadata(&self.lock) {
            Ok(lock) => lock.is_file() && lock.len() == 0,
            Err(error) => error.kind() == io::ErrorKind::NotFound,
        }
    }
}

/// Serializes recovery discovery through confirmed attachment across all UIs.
/// The file is never unlinked; only its owning guard releases the flock.
#[cfg(any(feature = "ui", feature = "host"))]
pub struct RecoveryLease {
    lock: File,
}

#[cfg(any(feature = "ui", feature = "host"))]
impl RecoveryLease {
    pub fn acquire(socket: &Path, timeout: std::time::Duration) -> Result<Self, PlatformError> {
        let directory_path = socket.parent().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "daemon socket has no runtime directory",
            )
        })?;
        let directory = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | O_NOFOLLOW | libc::O_CLOEXEC)
            .open(directory_path)?;
        let metadata = directory.metadata()?;
        validate_owner(directory_path, &metadata, current_uid())?;
        if metadata.mode() & 0o022 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "daemon recovery directory is writable by another user",
            )
            .into());
        }
        let lock_path = directory_path.join("cagentsd.recovery.lock");
        // Opening relative to the directory cannot follow a swapped path.
        let lock = File::from(crate::descriptor::openat(
            directory.as_raw_fd(),
            c"cagentsd.recovery.lock",
            libc::O_CREAT | libc::O_RDWR | libc::O_CLOEXEC | LOCK_OPEN_FLAGS,
            0o600,
        )?);
        let metadata = lock.metadata()?;
        validate_lock_file(&lock_path, &metadata, current_uid())?;
        if metadata.nlink() != 1 || metadata.mode() & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "daemon recovery lock is not a private, singly linked file",
            )
            .into());
        }
        let started = std::time::Instant::now();
        loop {
            // SAFETY: flock receives a live descriptor and scalar flags.
            if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Ok(Self { lock });
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::WouldBlock
                && error.kind() != io::ErrorKind::Interrupted
            {
                return Err(error.into());
            }
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "another terminal recovery is still awaiting attachment; retry after it completes",
                ).into());
            }
            std::thread::sleep(remaining.min(std::time::Duration::from_millis(20)));
        }
    }
}

#[cfg(any(feature = "ui", feature = "host"))]
impl Drop for RecoveryLease {
    fn drop(&mut self) {
        // A concurrently spawned child can inherit this open-file description
        // until exec closes CLOEXEC descriptors. Explicit unlock prevents that
        // unrelated child from extending the recovery critical section.
        // SAFETY: this guard owns the live locked descriptor.
        unsafe { libc::flock(self.lock.as_raw_fd(), libc::LOCK_UN) };
    }
}

/// Who hands a starting daemon a lease that is already held.
#[cfg(any(feature = "host", feature = "test-support"))]
#[derive(Clone, Copy, PartialEq, Eq)]
enum LeaseGiver {
    Updater,
    Supervisor,
}

#[cfg(any(feature = "host", feature = "test-support"))]
struct InheritedLease {
    lock: File,
    from: LeaseGiver,
}

/// The daemon's exclusive lease on its instance, released when dropped.
#[doc(hidden)]
pub struct HostLease {
    socket_path: PathBuf,
    lock: File,
    shared_handoff: bool,
    /// `None` for a lease no daemon serves under.
    turn: Option<DaemonTurn>,
    first_this_boot: bool,
    _store_maintenance: Option<crate::instance::OwnedLock>,
}

impl HostLease {
    /// Which daemon of this boot holds this lease.
    pub fn turn(&self) -> Option<DaemonTurn> {
        self.turn
    }

    /// Whether no daemon of this instance had settled a lineage epoch on this
    /// boot before this lease was acquired.
    pub fn first_this_boot(&self) -> bool {
        self.first_this_boot
    }

    #[cfg(any(feature = "host", feature = "test-support"))]
    pub fn acquire(paths: &RuntimePaths, proof: &HostSessionProof) -> Result<Self, PlatformError> {
        Self::acquire_with_handoff(paths, proof, None)
    }

    #[cfg(any(feature = "host", feature = "test-support"))]
    pub fn acquire_with_handoff(
        paths: &RuntimePaths,
        proof: &HostSessionProof,
        inherited: Option<File>,
    ) -> Result<Self, PlatformError> {
        Self::acquire_before_owner_write(paths, proof, inherited, |_, _| Ok(()))
    }

    /// Takes the lease a supervisor kept from a daemon that has ended. It kept
    /// the daemon's listener too, so clients can connect to the socket already.
    #[cfg(any(feature = "host", feature = "test-support"))]
    pub fn acquire_again(
        paths: &RuntimePaths,
        proof: &HostSessionProof,
        kept: File,
    ) -> Result<Self, PlatformError> {
        Self::acquire_with_copy_observation(
            paths,
            proof,
            Some(InheritedLease {
                lock: kept,
                from: LeaseGiver::Supervisor,
            }),
            |_, _| Ok(()),
            lease_taker_exited,
            |_| std::thread::sleep(PREDECESSOR_COPY_POLL),
        )
    }

    /// Another descriptor of this lease, for the supervisor to keep.
    #[cfg(feature = "host")]
    pub fn copy(&self) -> io::Result<File> {
        self.lock.try_clone()
    }

    #[cfg(any(feature = "host", feature = "test-support"))]
    pub(crate) fn acquire_before_owner_write(
        paths: &RuntimePaths,
        proof: &HostSessionProof,
        inherited: Option<File>,
        before_write: impl FnOnce(&File, &[u8]) -> io::Result<()>,
    ) -> Result<Self, PlatformError> {
        Self::acquire_with_copy_observation(
            paths,
            proof,
            inherited.map(|lock| InheritedLease {
                lock,
                from: LeaseGiver::Updater,
            }),
            before_write,
            lease_taker_exited,
            |_| std::thread::sleep(PREDECESSOR_COPY_POLL),
        )
    }

    #[cfg(any(feature = "host", feature = "test-support"))]
    fn acquire_with_copy_observation(
        paths: &RuntimePaths,
        proof: &HostSessionProof,
        inherited: Option<InheritedLease>,
        before_write: impl FnOnce(&File, &[u8]) -> io::Result<()>,
        taker_exited: impl Fn(&File) -> bool,
        mut wait: impl FnMut(LeaseWait),
    ) -> Result<Self, PlatformError> {
        prepare_runtime_directory(&paths.directory)?;
        let giver = inherited.as_ref().map(|lease| lease.from);
        let mut inherited = inherited.map(|lease| lease.lock);
        // A daemon that crashed can leave its lease and listener held for a
        // moment by a child it had forked and not yet execed: the child holds
        // a copy of every descriptor until exec closes them. Once the process
        // that took the lease has exited, and so has the daemon it records,
        // those copies are no one's, so wait for them to close rather than
        // refuse to start. Maintenance, seeding and an updater's reservation
        // are held by a live taker or under a live record, and refused at once.
        let grace = std::time::Instant::now() + PREDECESSOR_COPY_GRACE;
        let copies_closing = |lock: &File, taken: bool| {
            std::time::Instant::now() < grace
                && (taken || taker_exited(lock))
                && recorded_owner_exited(lock)
        };
        let mut shared_probe_since = None;
        let (lock, maintenance, publishing, lock_created) = loop {
            // Sharing the inventory description must not let startup publish
            // its PID while the updater is reading or converting the stopped
            // store. A wait releases it, so maintenance is not held off.
            let maintenance = store_maintenance_guard(paths)?;
            let (lock, lock_created) = if let Some(lock) = inherited.take() {
                lease_handoff::validate_inherited(&lock, paths)?;
                (lock, false)
            } else {
                let missing = match fs::symlink_metadata(&paths.lock) {
                    Ok(_) => false,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => true,
                    Err(error) => return Err(error.into()),
                };
                if missing {
                    let _ = record_boot_epoch_pending(&paths.directory, &proof.boot_id);
                }
                let lock = OpenOptions::new()
                    .create(true)
                    .read(true)
                    .write(true)
                    // Do not erase a live daemon's metadata before the lock is
                    // acquired. The writer truncates after exclusive ownership
                    // is proven.
                    .truncate(false)
                    .mode(PRIVATE_FILE_MODE)
                    .custom_flags(LOCK_OPEN_FLAGS)
                    .open(&paths.lock)?;
                (lock, missing)
            };
            validate_lock_file(&paths.lock, &lock.metadata()?, current_uid())?;
            // Adoption must not let the inventory lease escape into providers
            // or terminals even when a caller supplies a descriptor without
            // CLOEXEC.
            if unsafe { libc::fcntl(lock.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
                return Err(io::Error::last_os_error().into());
            }
            lock.set_permissions(fs::Permissions::from_mode(PRIVATE_FILE_MODE))?;
            // Fast-fail against a live exclusive owner before touching
            // `cagentsd.owner.lock`, so competing starts do not contend with
            // active status readers. Re-check exclusivity after `copies_closing`
            // in case the predecessor released the lease during the probe.
            if giver.is_none()
                && instance::exclusive_lock_is_held(&lock)?
                && !copies_closing(&lock, false)
                && instance::exclusive_lock_is_held(&lock)?
            {
                return Err(PlatformError::AlreadyRunning {
                    path: paths.socket.clone(),
                });
            }
            // Fence concurrent lock readers before taking `cagentsd.lock`, so
            // they never observe the predecessor's dead PID or a truncated
            // record while this daemon finishes acquiring and publishing.
            let publishing = owner_publish_guard(&paths.lock)?;
            let waiting = match try_inventory_lease(&lock, || {
                giver.is_none() && copies_closing(&lock, false)
            })? {
                InventoryLeaseAttempt::Acquired => {
                    break (lock, maintenance, publishing, lock_created);
                }
                InventoryLeaseAttempt::WaitForCopies => LeaseWait::InheritedLock,
                InventoryLeaseAttempt::SharedProbe
                    if shared_probe_since
                        .get_or_insert_with(std::time::Instant::now)
                        .elapsed()
                        < instance::PEER_PROBE_ALLOWANCE =>
                {
                    LeaseWait::SharedProbe
                }
                InventoryLeaseAttempt::Held | InventoryLeaseAttempt::SharedProbe => {
                    return Err(PlatformError::AlreadyRunning {
                        path: paths.socket.clone(),
                    });
                }
            };
            drop((lock, publishing, maintenance));
            wait(waiting);
        };
        // Holding the lease, only the predecessor's copies can still listen.
        // The supervisor's is the one this daemon goes on with.
        while giver != Some(LeaseGiver::Supervisor) {
            match recover_stale_socket(&paths.socket) {
                Err(PlatformError::AlreadyRunning { .. }) if copies_closing(&lock, true) => {
                    wait(LeaseWait::InheritedListener);
                }
                result => {
                    result?;
                    break;
                }
            }
        }
        let turn = next_turn(&lock, &proof.boot_id);
        let record = lock_owner_bytes(std::process::id(), proof, turn)?;
        before_write(&lock, &record)?;
        #[cfg(all(feature = "host", any(test, target_os = "macos")))]
        if giver.is_none()
            && let Some(runtime) = previous_boot_runtime(paths, &lock, &proof.boot_id)
        {
            holder_registry::retire_previous_boot(&runtime);
        }
        let pending_boot = if lock_created {
            None
        } else {
            boot_epoch_pending_contents(&paths.directory)
        };
        let pending_for_this_boot = pending_boot
            .as_deref()
            .is_some_and(|pending| pending == proof.boot_id.as_str());
        let first_this_boot = match giver {
            Some(LeaseGiver::Supervisor | LeaseGiver::Updater) => pending_for_this_boot,
            None => {
                let previous_boot_differs =
                    !lock_created && lock_recorded_different_boot(&lock, &proof.boot_id);
                let empty_lock_with_earlier_pending = !lock_created
                    && !previous_boot_differs
                    && !pending_for_this_boot
                    && pending_boot.is_some()
                    && lock.metadata().is_ok_and(|metadata| metadata.len() == 0);
                if previous_boot_differs || empty_lock_with_earlier_pending {
                    let _ = record_boot_epoch_pending(&paths.directory, &proof.boot_id);
                }
                pending_for_this_boot
                    || lock_created
                    || previous_boot_differs
                    || empty_lock_with_earlier_pending
            }
        };
        write_lock_owner_bytes(&lock, &record)?;
        drop(publishing);
        drop(maintenance);
        Ok(Self {
            socket_path: paths.socket.clone(),
            lock,
            shared_handoff: giver == Some(LeaseGiver::Updater),
            turn: Some(turn),
            first_this_boot,
            _store_maintenance: None,
        })
    }

    /// A closed listening socket is not proof that process shutdown completed.
    /// The inventory lease remains held until writers and the checkpoint drain.
    pub fn is_held(paths: &RuntimePaths) -> Result<bool, PlatformError> {
        Self::is_lock_held(&paths.lock)
    }

    pub fn is_held_at(socket: &Path) -> Result<bool, PlatformError> {
        Self::is_lock_held(&socket.with_file_name("cagentsd.lock"))
    }

    fn is_lock_held(path: &Path) -> Result<bool, PlatformError> {
        let lock = match OpenOptions::new()
            .read(true)
            .custom_flags(LOCK_OPEN_FLAGS)
            .open(path)
        {
            Ok(lock) => lock,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        validate_lock_file(path, &lock.metadata()?, current_uid())?;
        Ok(instance::exclusive_lock_is_held(&lock)?)
    }

    /// Holds the daemon's exclusive lease while a development fixture seeds
    /// the stores, so no daemon can start against them halfway. Unlike
    /// maintenance, the instance may never have run: the runtime directory and
    /// lock file are created as a starting daemon creates them.
    ///
    /// A window seeding the instance holds it too, so no daemon starts while
    /// the window writes.
    #[cfg(any(debug_assertions, feature = "development"))]
    #[doc(hidden)]
    pub fn acquire_for_seeding() -> Result<Self, String> {
        let paths = RuntimePaths::discover().map_err(|error| error.to_string())?;
        Self::acquire_for_seeding_at(&paths).map_err(|error| match error {
            PlatformError::AlreadyRunning { path } => format!(
                "A cagents daemon is running for this instance ({}). Stop it before seeding: \
                 `scripts/run-development --stop-instance NAME` for an instance, or stop the \
                 native-evidence session.",
                path.display()
            ),
            error => error.to_string(),
        })
    }

    #[cfg(any(debug_assertions, feature = "development"))]
    fn acquire_for_seeding_at(paths: &RuntimePaths) -> Result<Self, PlatformError> {
        #[cfg(feature = "host")]
        prepare_runtime_directory(&paths.directory)?;
        #[cfg(not(feature = "host"))]
        crate::secure_file::prepare_private_directory(&paths.directory)?;
        let _maintenance = store_maintenance_guard(paths)?;
        if fs::symlink_metadata(&paths.lock)
            .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
            && let Ok(boot_id) = read_boot_id()
        {
            let _ = record_boot_epoch_pending(&paths.directory, &boot_id);
        }
        let lock = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .mode(PRIVATE_FILE_MODE)
            .custom_flags(LOCK_OPEN_FLAGS)
            .open(&paths.lock)?;
        validate_lock_file(&paths.lock, &lock.metadata()?, current_uid())?;
        if !try_reserve_inventory_lease(&lock, std::thread::sleep)? {
            return Err(PlatformError::AlreadyRunning {
                path: paths.socket.clone(),
            });
        }
        recover_stale_socket(&paths.socket)?;
        Ok(Self {
            socket_path: paths.socket.clone(),
            lock,
            shared_handoff: false,
            turn: None,
            first_this_boot: false,
            _store_maintenance: None,
        })
    }

    /// Holds the daemon's exclusive inventory lease without claiming a serving
    /// incarnation. Used only by explicit checkpoint maintenance while stopped.
    ///
    /// A reboot clears the runtime directory, and no daemon need have started
    /// since. This creates the directory and lock file a daemon would, without
    /// metadata, so a status check still sees no daemon.
    pub(crate) fn acquire_for_maintenance(paths: &RuntimePaths) -> Result<Self, PlatformError> {
        prepare_runtime_directory(&paths.directory)?;
        let _maintenance = store_maintenance_guard(paths)?;
        Self::acquire_for_maintenance_under_guard(paths)
    }

    fn acquire_for_maintenance_under_guard(paths: &RuntimePaths) -> Result<Self, PlatformError> {
        if fs::symlink_metadata(&paths.lock)
            .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
            && let Ok(boot_id) = read_boot_id()
        {
            let _ = record_boot_epoch_pending(&paths.directory, &boot_id);
        }
        let lock = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .mode(PRIVATE_FILE_MODE)
            .custom_flags(LOCK_OPEN_FLAGS)
            .open(&paths.lock)?;
        validate_lock_file(&paths.lock, &lock.metadata()?, current_uid())?;
        if !try_reserve_inventory_lease(&lock, std::thread::sleep)? {
            return Err(PlatformError::AlreadyRunning {
                path: paths.socket.clone(),
            });
        }
        recover_stale_socket(&paths.socket)?;
        Ok(Self {
            socket_path: paths.socket.clone(),
            lock,
            shared_handoff: false,
            turn: None,
            first_this_boot: false,
            _store_maintenance: None,
        })
    }
}

#[cfg(feature = "host")]
impl HostLease {
    /// [`Self::acquire_for_maintenance`] for shared-model store maintenance,
    /// which also excludes a daemon that inherits the lease.
    pub fn acquire_for_store_maintenance(
        paths: &RuntimePaths,
        inherited: Option<File>,
    ) -> Result<Self, PlatformError> {
        prepare_runtime_directory(&paths.directory)?;
        let maintenance = store_maintenance_guard(paths)?;
        if let Some(mut lock) = inherited {
            lease_handoff::validate_inherited(&lock, paths)?;
            lock.seek(SeekFrom::Start(0))?;
            let stored: StoredLockMetadata = read_lock_metadata(&mut lock)?;
            if !recorded_daemon_exited(stored.pid)? {
                return Err(PlatformError::AlreadyRunning {
                    path: paths.socket.clone(),
                });
            }
            recover_stale_socket(&paths.socket)?;
            return Ok(Self {
                socket_path: paths.socket.clone(),
                lock,
                shared_handoff: true,
                turn: None,
                first_this_boot: false,
                _store_maintenance: Some(maintenance),
            });
        }
        let mut lease = Self::acquire_for_maintenance_under_guard(paths)?;
        lease._store_maintenance = Some(maintenance);
        Ok(lease)
    }
}

/// Independent open descriptions serialize store work and initial lock
/// creation with inherited lease adoption. Startup holds this only until its
/// live PID has been published; maintenance holds it until the store operation
/// has finished.
fn store_maintenance_guard(
    paths: &RuntimePaths,
) -> Result<crate::instance::OwnedLock, PlatformError> {
    let path = paths.directory.join("cagentsd.store-maintenance.lock");
    let lock = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .mode(PRIVATE_FILE_MODE)
        .custom_flags(LOCK_OPEN_FLAGS | libc::O_CLOEXEC)
        .open(&path)?;
    validate_lock_file(&path, &lock.metadata()?, current_uid())?;
    crate::instance::owned_file_lock(lock, libc::LOCK_EX | libc::LOCK_NB).map_err(|error| {
        if error.kind() == io::ErrorKind::WouldBlock {
            PlatformError::AlreadyRunning {
                path: paths.socket.clone(),
            }
        } else {
            error.into()
        }
    })
}

const LOCK_METADATA_EOF_RETRY: std::time::Duration = std::time::Duration::from_millis(25);
const OWNER_PUBLISH_POLL: std::time::Duration = std::time::Duration::from_millis(2);
#[cfg(any(feature = "host", feature = "test-support"))]
const OWNER_PUBLISH_ACQUIRE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
/// Exceeds `PREDECESSOR_COPY_GRACE` (5s) with margin for stale-socket recovery
/// and syncing the owner record.
const OWNER_PUBLISH_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

fn owner_publish_lock_path(lock_path: &Path) -> PathBuf {
    lock_path.with_file_name("cagentsd.owner.lock")
}

/// Held exclusively by a starting daemon or standing-in supervisor while
/// acquiring `cagentsd.lock` and publishing its owner record.
#[cfg(any(feature = "host", feature = "test-support"))]
pub(crate) fn owner_publish_guard(
    lock_path: &Path,
) -> Result<crate::instance::OwnedLock, PlatformError> {
    let path = owner_publish_lock_path(lock_path);
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .mode(PRIVATE_FILE_MODE)
        .custom_flags(LOCK_OPEN_FLAGS | libc::O_CLOEXEC)
        .open(&path)?;
    validate_lock_file(&path, &file.metadata()?, current_uid())?;
    file.set_permissions(fs::Permissions::from_mode(PRIVATE_FILE_MODE))?;
    let deadline = std::time::Instant::now() + OWNER_PUBLISH_ACQUIRE_TIMEOUT;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(crate::instance::OwnedLock::held(file)),
            Err(fs::TryLockError::WouldBlock) => {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "timed out waiting for daemon lock metadata readers",
                    )
                    .into());
                }
                std::thread::sleep(OWNER_PUBLISH_POLL.min(remaining));
            }
            Err(fs::TryLockError::Error(error)) => return Err(error.into()),
        }
    }
}

/// Waits out any in-progress daemon owner publication and holds a shared lock
/// while reading `cagentsd.lock`. Never creates the file.
fn read_owner_publish_guard(
    lock_path: &Path,
) -> Result<Option<crate::instance::OwnedLock>, PlatformError> {
    let path = owner_publish_lock_path(lock_path);
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(LOCK_OPEN_FLAGS | libc::O_CLOEXEC)
        .open(&path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    validate_lock_file(&path, &file.metadata()?, current_uid())?;
    let deadline = std::time::Instant::now() + OWNER_PUBLISH_READ_TIMEOUT;
    loop {
        match file.try_lock_shared() {
            Ok(()) => return Ok(Some(crate::instance::OwnedLock::held(file))),
            Err(fs::TryLockError::WouldBlock) => {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "timed out waiting for daemon lock metadata publication",
                    )
                    .into());
                }
                std::thread::sleep(OWNER_PUBLISH_POLL.min(remaining));
            }
            Err(fs::TryLockError::Error(error)) => return Err(error.into()),
        }
    }
}

/// Reads `cagentsd.lock` metadata from offset 0, briefly retrying EOF while
/// `lock` remains held (covering unguarded `write_lock_owner_bytes` callers
/// while still failing with `LockMetadata` on a permanently empty held lock).
fn read_lock_metadata_while_held<T: serde::de::DeserializeOwned>(
    lock: &mut File,
) -> Result<T, PlatformError> {
    read_lock_metadata_while_held_with(lock, LOCK_METADATA_EOF_RETRY, std::thread::sleep)
}

fn read_lock_metadata_while_held_with<T: serde::de::DeserializeOwned>(
    lock: &mut File,
    timeout: std::time::Duration,
    mut on_retry: impl FnMut(std::time::Duration),
) -> Result<T, PlatformError> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        lock.seek(SeekFrom::Start(0))?;
        match read_lock_metadata::<T>(&mut *lock) {
            Ok(metadata) => return Ok(metadata),
            Err(PlatformError::LockMetadata(error)) if error.is_eof() => {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() || !instance::exclusive_lock_is_held(lock)? {
                    return Err(PlatformError::LockMetadata(error));
                }
                on_retry(OWNER_PUBLISH_POLL.min(remaining));
            }
            Err(error) => return Err(error),
        }
    }
}

const BOOT_EPOCH_PENDING_FILE: &str = "lineage-epoch-pending";

fn boot_epoch_pending_path(directory: &Path) -> PathBuf {
    directory.join(BOOT_EPOCH_PENDING_FILE)
}

fn record_boot_epoch_pending(directory: &Path, boot_id: &BootId) -> io::Result<()> {
    let path = boot_epoch_pending_path(directory);
    let mut file = tempfile::Builder::new()
        .prefix(".lineage-epoch-pending-")
        .permissions(fs::Permissions::from_mode(PRIVATE_FILE_MODE))
        .tempfile_in(directory)?;
    io::Write::write_all(file.as_file_mut(), boot_id.as_str().as_bytes())?;
    file.as_file().sync_data()?;
    file.persist(&path).map_err(|error| error.error)?;
    Ok(())
}

#[cfg(any(feature = "host", feature = "test-support"))]
fn boot_epoch_pending_contents(directory: &Path) -> Option<String> {
    let path = boot_epoch_pending_path(directory);
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(LOCK_OPEN_FLAGS | libc::O_CLOEXEC)
        .open(&path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    if validate_lock_file(&path, &metadata, current_uid()).is_err() || metadata.len() > 256 {
        return None;
    }
    let mut contents = String::new();
    io::Read::read_to_string(&mut file, &mut contents).ok()?;
    let trimmed = contents.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

#[cfg(any(feature = "host", feature = "test-support"))]
fn lock_recorded_different_boot(lock: &File, current_boot: &BootId) -> bool {
    #[derive(Deserialize)]
    struct Previous {
        pid: u32,
        proof: HostSessionProof,
    }
    lease_handoff::read_owner_bytes(lock)
        .ok()
        .and_then(|record| serde_json::from_slice::<Previous>(&record).ok())
        .is_some_and(|previous| {
            previous.pid > 1
                && previous.proof.is_complete()
                && previous.proof.boot_id != *current_boot
        })
}

/// Clears the pending first-boot marker once `lineage_birth::open_instance_epoch`
/// has run for this boot.
#[cfg(any(feature = "host", feature = "test-support"))]
pub fn settle_boot_epoch(runtime_directory: &Path) {
    let _ = fs::remove_file(boot_epoch_pending_path(runtime_directory));
}

/// How long a starting daemon waits for a crashed predecessor's forked
/// children to close their copies of its lease and listener. A child execs
/// within moments, a little longer on a loaded host. The saved-data claim,
/// taken next, waits as long for the same predecessor.
#[cfg(any(feature = "host", feature = "test-support"))]
const PREDECESSOR_COPY_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

#[cfg(any(feature = "host", feature = "test-support"))]
const PREDECESSOR_COPY_POLL: std::time::Duration = std::time::Duration::from_millis(5);

#[cfg(any(feature = "host", feature = "test-support"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LeaseWait {
    InheritedLock,
    SharedProbe,
    InheritedListener,
}

enum InventoryLeaseAttempt {
    Acquired,
    WaitForCopies,
    SharedProbe,
    Held,
}

fn try_inventory_lease(
    lock: &File,
    copies_closing: impl FnOnce() -> bool,
) -> io::Result<InventoryLeaseAttempt> {
    match lock.try_lock() {
        Ok(()) => Ok(InventoryLeaseAttempt::Acquired),
        Err(fs::TryLockError::WouldBlock) if copies_closing() => {
            Ok(InventoryLeaseAttempt::WaitForCopies)
        }
        // The last copy may have closed between the failed flock and the
        // owner check. Try the lease again before refusing it.
        Err(fs::TryLockError::WouldBlock) => match lock.try_lock() {
            Ok(()) => Ok(InventoryLeaseAttempt::Acquired),
            // A shared observer owns no daemon state and releases its probe
            // immediately. Give it a bounded chance to leave the lease free.
            Err(fs::TryLockError::WouldBlock) => {
                if instance::exclusive_lock_is_held(lock)? {
                    Ok(InventoryLeaseAttempt::Held)
                } else {
                    Ok(InventoryLeaseAttempt::SharedProbe)
                }
            }
            Err(fs::TryLockError::Error(error)) => Err(error),
        },
        Err(fs::TryLockError::Error(error)) => Err(error),
    }
}

/// Try to reserve a stopped runtime, allowing a short shared status probe
/// to finish. A live exclusive owner needs an explicit handoff.
fn try_reserve_inventory_lease(
    lock: &File,
    mut wait: impl FnMut(std::time::Duration),
) -> io::Result<bool> {
    let deadline = std::time::Instant::now() + instance::PEER_PROBE_ALLOWANCE;
    loop {
        match try_inventory_lease(lock, || false)? {
            InventoryLeaseAttempt::Acquired => return Ok(true),
            InventoryLeaseAttempt::SharedProbe => {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    return Ok(false);
                }
                wait(instance::PEER_PROBE_POLL.min(remaining));
            }
            InventoryLeaseAttempt::Held | InventoryLeaseAttempt::WaitForCopies => {
                return Ok(false);
            }
        }
    }
}

/// Whether every process that took a lock on the lease file has exited, so
/// whatever still holds it holds only an inherited copy. The kernel lists
/// each flock under the process that took it, and keeps listing that pid
/// after the process exits (or 0, past a pid namespace). A file system can
/// report another device here than `stat` does, so only the inode is
/// matched: a lock on another file with the same inode can only keep this
/// from answering yes. A live taker hidden in another pid namespace also
/// reads as 0, which costs that start the wait before it is refused. Darwin
/// cannot tell, and refuses as before.
#[cfg(any(feature = "host", feature = "test-support"))]
fn lease_taker_exited(lock: &File) -> bool {
    #[cfg(target_os = "linux")]
    {
        let (Ok(metadata), Ok(locks)) = (lock.metadata(), fs::read_to_string("/proc/locks")) else {
            return false;
        };
        lease_taker_exited_from(metadata.ino(), &locks)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = lock;
        false
    }
}

#[cfg(all(target_os = "linux", any(feature = "host", feature = "test-support")))]
fn lease_taker_exited_from(inode: u64, locks: &str) -> bool {
    let inode = inode.to_string();
    let mut takers = 0;
    for line in locks.lines() {
        // `N: FLOCK ADVISORY WRITE PID MAJOR:MINOR:INODE START END`;
        // a blocked waiter's line has `->` after the number.
        let fields = line.split_ascii_whitespace().collect::<Vec<_>>();
        if fields.get(1) != Some(&"FLOCK")
            || fields.get(5).and_then(|id| id.rsplit(':').next()) != Some(inode.as_str())
        {
            continue;
        }
        takers += 1;
        let exited = match fields[4].parse::<u32>() {
            Ok(0) => true,
            Ok(pid) => pid > 1 && recorded_daemon_exited(pid).unwrap_or(false),
            Err(_) => false,
        };
        if !exited {
            return false;
        }
    }
    takers > 0
}

/// Whether the daemon this lease file records has exited. A record that
/// cannot be read names no daemon that can be shown gone, as when the lease
/// is held for maintenance before any daemon ran.
#[cfg(any(feature = "host", feature = "test-support"))]
fn recorded_owner_exited(mut lock: &File) -> bool {
    // The owner's record is written in place, never through this offset.
    lock.seek(SeekFrom::Start(0)).is_ok()
        && read_lock_metadata::<StoredLockMetadata>(lock).is_ok_and(|stored| {
            stored.pid > 1 && recorded_daemon_exited(stored.pid).unwrap_or(false)
        })
}

/// The lease's owner proof is synced before the daemon can launch any holder
/// in this runtime directory. With the exclusive lease held, a previous boot
/// UUID proves there has been no serving daemon here in this boot. Missing or
/// damaged metadata grants no cleanup authority.
#[cfg(all(feature = "host", any(test, target_os = "macos")))]
fn previous_boot_runtime(
    paths: &RuntimePaths,
    lock: &File,
    boot: &BootId,
) -> Option<crate::fs_safety::Root> {
    use crate::fs_safety::{Root, metadata_beneath};

    let (previous, pid) = lease_handoff::recorded_owner(lock).ok()?;
    let previous_boot = uuid::Uuid::parse_str(previous.boot_id.as_str()).ok()?;
    let current_boot = uuid::Uuid::parse_str(boot.as_str()).ok()?;
    if pid <= 1 || !previous.is_complete() || previous_boot == current_boot {
        return None;
    }
    // Retain the directory that names the held lease so a replacement path
    // cannot redirect cleanup to another daemon's registry.
    if paths.lock.parent()? != paths.directory {
        return None;
    }
    let runtime = Root::open_local(&paths.directory).ok()?;
    let named = metadata_beneath(&runtime, Path::new(paths.lock.file_name()?)).ok()?;
    let held = lock.metadata().ok()?;
    validate_lock_file(&paths.lock, &named, current_uid()).ok()?;
    ((named.dev(), named.ino()) == (held.dev(), held.ino())).then_some(runtime)
}

#[cfg(any(feature = "host", feature = "test-support"))]
fn recorded_daemon_exited(pid: u32) -> io::Result<bool> {
    if pid <= 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid daemon PID",
        ));
    }
    match PinnedProcess::open(pid) {
        Ok(process) => process.exited(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error),
    }
}

impl Drop for HostLease {
    fn drop(&mut self) {
        // The next daemon goes on with this lease and listener.
        #[cfg(feature = "host")]
        if supervision::SERVICE.restarts() {
            return;
        }
        match fs::remove_file(&self.socket_path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => {}
        }
        // An adopted description is also the worker's failure reservation;
        // only closing our copy preserves it until failure has been recorded.
        // SAFETY: the file descriptor remains live for the duration of Drop.
        if !self.shared_handoff {
            let _ = unsafe { libc::flock(self.lock.as_raw_fd(), libc::LOCK_UN) };
        }
    }
}

#[cfg(any(
    feature = "host",
    feature = "test-support",
    all(test, target_os = "macos")
))]
#[derive(Serialize)]
struct LockMetadata<'a> {
    pid: u32,
    proof: &'a HostSessionProof,
    turn: DaemonTurn,
}

#[cfg(any(
    feature = "host",
    feature = "test-support",
    all(test, target_os = "macos")
))]
pub(crate) fn lock_owner_bytes(
    pid: u32,
    proof: &HostSessionProof,
    turn: DaemonTurn,
) -> io::Result<Vec<u8>> {
    let mut record = serde_json::to_vec(&LockMetadata { pid, proof, turn })?;
    record.push(b'\n');
    Ok(record)
}

/// The turn of the daemon that takes this lease in `boot`. The record of an
/// earlier boot, a torn one, and one by a daemon that names no turn say
/// nothing of this boot's turns, and the new daemon's proof differs from
/// theirs, so counting starts over.
#[cfg(any(feature = "host", feature = "test-support"))]
fn next_turn(lock: &File, boot: &BootId) -> DaemonTurn {
    #[derive(Deserialize)]
    struct Previous {
        proof: HostSessionProof,
        turn: DaemonTurn,
    }
    lease_handoff::read_owner_bytes(lock)
        .ok()
        .and_then(|record| serde_json::from_slice::<Previous>(&record).ok())
        .filter(|previous| previous.proof.is_complete() && previous.proof.boot_id == *boot)
        .map_or(DaemonTurn::FIRST, |previous| previous.turn.next())
}

/// Names this process in the record of a lease it keeps for the next daemon, so
/// that whoever stops the daemon in between finds this one instead. The proof
/// and the turn stay those of the daemon that ended, which the next one counts
/// on from.
#[cfg(feature = "host")]
pub fn stand_in_for_daemon(lock: &File, lock_path: &Path) -> io::Result<()> {
    #[derive(Deserialize)]
    struct Ended {
        proof: HostSessionProof,
        turn: DaemonTurn,
    }
    let named = match fs::symlink_metadata(lock_path) {
        Ok(named) => named,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let held = lock.metadata()?;
    if !named.is_file() || (held.dev(), held.ino()) != (named.dev(), named.ino()) {
        return Ok(());
    }
    validate_lock_file(lock_path, &held, current_uid()).map_err(io::Error::other)?;
    let _publishing = owner_publish_guard(lock_path).map_err(io::Error::other)?;
    let Ended { proof, turn } = serde_json::from_slice(&lease_handoff::read_owner_bytes(lock)?)?;
    write_lock_owner_bytes(lock, &lock_owner_bytes(std::process::id(), &proof, turn)?)
}

/// Keep the inode and the single JSON record legacy readers expect. If the
/// writer dies after truncation, the file contains a prefix of these bytes.
#[cfg(any(feature = "host", target_os = "macos", feature = "test-support"))]
pub(crate) fn write_lock_owner_bytes(lock: &File, bytes: &[u8]) -> io::Result<()> {
    use std::os::unix::fs::FileExt;

    lock.set_len(0)?;
    lock.write_all_at(bytes, 0)?;
    lock.sync_data()
}

#[derive(Deserialize)]
struct StoredLockMetadata {
    pid: u32,
}

/// Reads the PID currently recorded in the held daemon lock beside `socket`,
/// waiting out any in-progress owner publication. Returns `Ok(None)` when the
/// lock is absent or unheld.
pub(crate) fn locked_owner_pid_at(socket: &Path) -> Result<Option<u32>, PlatformError> {
    let lock_path = socket.with_file_name("cagentsd.lock");
    let mut lock = match OpenOptions::new()
        .read(true)
        .custom_flags(LOCK_OPEN_FLAGS | libc::O_CLOEXEC)
        .open(&lock_path)
    {
        Ok(lock) => lock,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    validate_lock_file(&lock_path, &lock.metadata()?, current_uid())?;
    if !instance::exclusive_lock_is_held(&lock)? {
        return Ok(None);
    }
    let publish = read_owner_publish_guard(&lock_path)?;
    if !instance::exclusive_lock_is_held(&lock)? {
        return Ok(None);
    }
    let result = read_lock_metadata_while_held::<StoredLockMetadata>(&mut lock);
    drop(publish);
    let stored = match result {
        Ok(stored) => stored,
        Err(error) => {
            if !instance::exclusive_lock_is_held(&lock)? {
                return Ok(None);
            }
            return Err(error);
        }
    };
    if stored.pid <= 1 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid daemon PID").into());
    }
    Ok(Some(stored.pid))
}

/// Distinguish a live daemon process from an updater's retained reservation.
/// A successful handshake establishes serving readiness separately; a live
/// process still holding the recorded descriptor can be starting or stopping.
pub fn daemon_process_alive_at(paths: &RuntimePaths) -> Result<bool, PlatformError> {
    let mut lock = match OpenOptions::new()
        .read(true)
        .custom_flags(LOCK_OPEN_FLAGS | libc::O_CLOEXEC)
        .open(&paths.lock)
    {
        Ok(lock) => lock,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    validate_lock_file(&paths.lock, &lock.metadata()?, current_uid())?;
    if !instance::exclusive_lock_is_held(&lock)? {
        return Ok(false);
    }
    let stored: StoredLockMetadata = {
        let publish = read_owner_publish_guard(&paths.lock)?;
        if !instance::exclusive_lock_is_held(&lock)? {
            return Ok(false);
        }
        let result = read_lock_metadata_while_held(&mut lock);
        drop(publish);
        match result {
            Ok(stored) => stored,
            Err(error) => {
                if !instance::exclusive_lock_is_held(&lock)? {
                    return Ok(false);
                }
                return Err(error);
            }
        }
    };
    if stored.pid <= 1 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid daemon PID").into());
    }
    // Pin and check exit before inspecting descriptors: an exited zombie has
    // no descriptors even though its record and pin still exist.
    let process = match PinnedProcess::open(stored.pid) {
        Ok(process) => process,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    // A process can finish while its descriptor ownership is being inspected;
    // every answer below refuses to describe one that has.
    let ownership = (|| -> io::Result<bool> {
        if process.uid()? != current_uid() {
            return Err(io::Error::other(
                "the recorded daemon belongs to another user",
            ));
        }
        process.holds_open(&lock.metadata()?)
    })();
    match ownership {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        ownership => ownership.map_err(Into::into),
    }
}

/// Locate the executable of this instance's live, kernel-verified lock owner.
/// Update coordination uses its sibling CLI to speak the owner's own protocol.
pub(crate) fn running_executable() -> Result<Option<PathBuf>, PlatformError> {
    running_executable_at(&RuntimePaths::discover()?)
}

pub(crate) fn running_executable_at(
    paths: &RuntimePaths,
) -> Result<Option<PathBuf>, PlatformError> {
    // The pinned owner answers for itself, so a successor to its pid cannot.
    Ok(running_process_at(paths)?
        .map(|process| process.executable())
        .transpose()?)
}

/// Pins this instance's live, kernel-verified lock owner.
pub(crate) fn running_process_at(
    paths: &RuntimePaths,
) -> Result<Option<PinnedProcess>, PlatformError> {
    let mut lock = match OpenOptions::new()
        .read(true)
        .custom_flags(LOCK_OPEN_FLAGS)
        .open(&paths.lock)
    {
        Ok(lock) => lock,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    daemon_pidfd_from_lock(&mut lock, paths)
}

/// Authenticate the current socket against the daemon's exclusive lease before
/// using a new incarnation as evidence that an old owner has been replaced.
/// Merely reaching a socket (or receiving a proof mismatch) is not authority.
pub fn replacement_owner(socket: &Path, proof: &HostSessionProof) -> Result<u32, PlatformError> {
    let (pid, owner) = lease_owner_process(&socket.with_file_name("cagentsd.lock"), proof)?;
    crate::terminal_ipc::client_session::connect_until_with_owner(
        socket,
        std::time::Instant::now() + crate::control::io_timeout(),
        &owner,
    )?;
    Ok(pid)
}

/// A lock's JSON metadata, read from the current offset to its end.
/// `serde_json::from_reader` takes an unbuffered file one byte per `read(2)`;
/// the daemon's lock is read on every discovery and on every request a
/// retained actor authorizes, about 190 reads each. This reads it at once.
/// Like `from_reader`, it reads to the end and refuses trailing data.
fn read_lock_metadata<T: serde::de::DeserializeOwned>(
    mut lock: impl io::Read,
) -> Result<T, PlatformError> {
    let mut metadata = Vec::with_capacity(512);
    io::Read::read_to_end(&mut lock, &mut metadata)?;
    Ok(serde_json::from_slice(&metadata)?)
}

/// The process that serves as the daemon, as the lock it holds open records
/// it, without asking it anything. An updated daemon adopted the lock from the
/// one before, which the kernel still names as its owner.
#[cfg(feature = "ui")]
pub(crate) fn serving_pid(paths: &RuntimePaths) -> Result<u32, PlatformError> {
    #[derive(Deserialize)]
    struct Metadata {
        pid: u32,
    }
    let mut lock = OpenOptions::new()
        .read(true)
        .custom_flags(LOCK_OPEN_FLAGS)
        .open(&paths.lock)?;
    validate_lock_file(&paths.lock, &lock.metadata()?, current_uid())?;
    let metadata: Metadata = {
        let _publish = read_owner_publish_guard(&paths.lock)?;
        read_lock_metadata_while_held(&mut lock)?
    };
    open_validated_pidfd(&lock, metadata.pid)?;
    Ok(metadata.pid)
}

/// Validate the exclusive owner before its public listener exists. Holders use
/// this during startup adoption, and compare it to the connecting peer's PID.
pub fn lease_owner(lock_path: &Path, proof: &HostSessionProof) -> Result<u32, PlatformError> {
    lease_owner_process(lock_path, proof).map(|(pid, _)| pid)
}

/// Pin the authenticated serving owner before requesting shutdown. The pidfd
/// survives lease release and cannot follow a replacement or a reused PID.
pub struct ShutdownTarget {
    process: PinnedProcess,
}

impl ShutdownTarget {
    pub fn pin(socket: &Path, proof: &HostSessionProof) -> Result<Self, PlatformError> {
        let (_, process) = lease_owner_process(&socket.with_file_name("cagentsd.lock"), proof)?;
        Ok(Self { process })
    }

    /// Pins the process holding the runtime lease without asking it anything,
    /// so this also works for a daemon whose wire protocol is unknown. `None`
    /// means no live daemon holds the lease, including a holder whose recorded
    /// identity failed validation and was recovered; a stale listener was then
    /// removed.
    fn pin_lock_owner(
        lock: &mut File,
        paths: &RuntimePaths,
    ) -> Result<Option<Self>, PlatformError> {
        Ok(daemon_pidfd_from_lock(lock, paths)?.map(|process| Self { process }))
    }

    pub fn wait(&self, timeout: std::time::Duration) -> io::Result<bool> {
        self.process.wait_for_exit(timeout)
    }

    /// Sends SIGTERM to the pinned process only. One that already exited is
    /// not an error: it is stopping either way.
    fn terminate(&self) -> io::Result<()> {
        self.process.signal(libc::SIGTERM).map(drop)
    }

    /// The pinned process's ID, for messages only.
    fn pid(&self) -> Option<u32> {
        Some(self.process.pid())
    }
}

pub fn lease_owner_process(
    lock_path: &Path,
    proof: &HostSessionProof,
) -> Result<(u32, PinnedProcess), PlatformError> {
    #[derive(Deserialize)]
    struct RecoveryMetadata {
        pid: u32,
        proof: HostSessionProof,
    }

    let mut lock = OpenOptions::new()
        .read(true)
        .custom_flags(LOCK_OPEN_FLAGS)
        .open(lock_path)?;
    validate_lock_file(lock_path, &lock.metadata()?, current_uid())?;
    // SAFETY: flock receives a live descriptor and no pointers.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        // SAFETY: this descriptor owns the lock just acquired.
        let _ = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_UN) };
        return Err(io::Error::other("daemon ownership is not held").into());
    }
    let error = io::Error::last_os_error();
    if error.kind() != io::ErrorKind::WouldBlock {
        return Err(error.into());
    }
    let metadata: RecoveryMetadata = {
        let publish = read_owner_publish_guard(lock_path)?;
        if !instance::exclusive_lock_is_held(&lock)? {
            return Err(io::Error::other("daemon ownership is not held").into());
        }
        let result = read_lock_metadata_while_held(&mut lock);
        drop(publish);
        match result {
            Ok(metadata) => metadata,
            Err(error) => {
                if !instance::exclusive_lock_is_held(&lock)? {
                    return Err(io::Error::other("daemon ownership is not held").into());
                }
                return Err(error);
            }
        }
    };
    if !proof.is_complete() || metadata.proof != *proof || read_boot_id()? != proof.boot_id {
        return Err(io::Error::other("daemon lease does not match its discovery proof").into());
    }
    let process = open_validated_pidfd(&lock, metadata.pid)?;
    Ok((metadata.pid, process))
}

/// Stops the daemon identified by the current instance's lock and waits up to
/// `timeout` for that exact process to exit. Returns whether one was running.
///
/// No protocol request is made, so this works across versions. The pidfd is
/// opened before `/proc` validation, so PID reuse cannot redirect the signal
/// after the lock owner has been authenticated, and the wait cannot be
/// satisfied by a replacement that took over the lease in the meantime.
pub fn terminate_daemon_from_lock(timeout: std::time::Duration) -> Result<bool, PlatformError> {
    terminate_daemon_at(&RuntimePaths::discover()?, timeout)
}

fn terminate_daemon_at(
    paths: &RuntimePaths,
    timeout: std::time::Duration,
) -> Result<bool, PlatformError> {
    let mut lock = match OpenOptions::new()
        .read(true)
        .custom_flags(LOCK_OPEN_FLAGS)
        .open(&paths.lock)
    {
        Ok(lock) => lock,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            verify_no_socket_running(&paths.socket)?;
            return Ok(false);
        }
        Err(error) => return Err(error.into()),
    };
    let Some(target) = ShutdownTarget::pin_lock_owner(&mut lock, paths)? else {
        return Ok(false);
    };
    target.terminate()?;
    if !target.wait(timeout)? {
        let process = target
            .pid()
            .map(|pid| format!(" (process {pid})"))
            .unwrap_or_default();
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!(
                "the daemon{process} did not exit within {} seconds of SIGTERM; it may still be stopping its sessions. Wait for it to exit before starting another daemon",
                timeout.as_secs()
            ),
        )
        .into());
    }
    remove_exited_owner_socket(&lock, paths).map_err(|error| {
        io::Error::other(format!(
            "the daemon exited, but its socket at {} could not be removed: {error}",
            paths.socket.display()
        ))
    })?;
    Ok(true)
}

/// A daemon that exits normally removes its listener before releasing the
/// lease; one that crashed can leave it. Remove it only while this lease is
/// still unheld and still the one at the lock path: a successor that already
/// took over keeps its lease and listener.
fn remove_exited_owner_socket(lock: &File, paths: &RuntimePaths) -> Result<(), PlatformError> {
    // SAFETY: lock owns a live descriptor and flock takes scalar values.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let error = io::Error::last_os_error();
        return if error.kind() == io::ErrorKind::WouldBlock {
            Ok(())
        } else {
            Err(error.into())
        };
    }
    let recovered = recover_stale_socket_under_current_lock(lock, paths);
    // SAFETY: this descriptor owns the lock acquired above.
    let _ = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_UN) };
    recovered
}

/// A confirmation pins the process before it is displayed. A successor cannot
/// inherit the person's approval merely by acquiring the same lock pathname.
#[derive(Debug)]
pub struct RestartTarget {
    /// `None` only for the inert UI fixture, which can name no process.
    process: Option<PinnedProcess>,
    proof: HostSessionProof,
}

/// Pins the running daemon so a confirmation dialog can stop that exact
/// process before starting a replacement, or returns `Ok(None)` when confirmed
/// that no daemon is running and only starting one is needed.
pub fn restart_target() -> Result<Option<RestartTarget>, PlatformError> {
    restart_target_at(&RuntimePaths::discover()?)
}

fn restart_target_at(paths: &RuntimePaths) -> Result<Option<RestartTarget>, PlatformError> {
    #[derive(Deserialize)]
    struct Metadata {
        pid: u32,
        proof: HostSessionProof,
    }
    let mut lock = match OpenOptions::new()
        .read(true)
        .custom_flags(LOCK_OPEN_FLAGS)
        .open(&paths.lock)
    {
        Ok(lock) => lock,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            verify_no_socket_running(&paths.socket)?;
            return Ok(None);
        }
        Err(error) => return Err(error.into()),
    };
    let Some(_discovered) = daemon_pidfd_from_lock(&mut lock, paths)? else {
        return Ok(None);
    };
    let metadata: Metadata = {
        let _publish = read_owner_publish_guard(&paths.lock)?;
        read_lock_metadata_while_held(&mut lock)?
    };
    let process = open_validated_pidfd(&lock, metadata.pid)?;
    if lease_owner(&paths.lock, &metadata.proof)? != metadata.pid {
        return Err(io::Error::other("daemon ownership changed while opening confirmation").into());
    }
    Ok(Some(RestartTarget {
        process: Some(process),
        proof: metadata.proof,
    }))
}

impl RestartTarget {
    /// An inert UI state-machine fixture. It names no process and cannot
    /// signal one; tests must drop restart tasks without polling them.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn inert_for_ui_test() -> Self {
        Self {
            process: None,
            proof: HostSessionProof {
                host_session_id: crate::model::HostSessionId::new("inert-ui-test"),
                boot_id: BootId::new("inert-ui-test"),
                host_incarnation: crate::model::HostIncarnation::new("inert-ui-test"),
            },
        }
    }

    /// Which daemon this pins, for a confirmation given to another process.
    pub fn proof(&self) -> &HostSessionProof {
        &self.proof
    }

    /// Try graceful termination, then finish the same confirmed process if it
    /// cannot respond. The kernel descriptor fences PID reuse throughout.
    pub fn terminate(&self) -> Result<(), PlatformError> {
        self.terminate_at(
            &RuntimePaths::discover()?,
            std::time::Duration::from_secs(5),
        )
    }

    fn terminate_at(
        &self,
        paths: &RuntimePaths,
        grace: std::time::Duration,
    ) -> Result<(), PlatformError> {
        self.terminate_while(paths, grace, || Ok(()))
    }

    /// [`Self::terminate`] for a confirmation that rests on more than who the
    /// daemon is: `holds` is asked before each of the two signals, and an error
    /// sends none.
    pub(crate) fn terminate_while<E: From<PlatformError>>(
        &self,
        paths: &RuntimePaths,
        grace: std::time::Duration,
        mut holds: impl FnMut() -> Result<(), E>,
    ) -> Result<(), E> {
        let process = self.process().map_err(PlatformError::from)?;
        let mut confirm = || -> Result<(), E> {
            holds()?;
            // Last, as it is what says that this process is still the daemon.
            if lease_owner(&paths.lock, &self.proof)? != process.pid() {
                return Err(
                    PlatformError::from(io::Error::other("daemon ownership changed")).into(),
                );
            }
            Ok(())
        };
        let signal = |signal| process.signal(signal).map_err(PlatformError::from);
        let exits = |wait| process.wait_for_exit(wait).map_err(PlatformError::from);
        confirm()?;
        signal(libc::SIGTERM)?;
        if exits(grace)? {
            return Ok(());
        }
        // If ownership changed during the wait, do not kill anything on
        // behalf of an obsolete confirmation.
        if let Err(error) = confirm() {
            return if exits(std::time::Duration::ZERO)? {
                Ok(())
            } else {
                Err(error)
            };
        }
        signal(libc::SIGKILL)?;
        if !exits(std::time::Duration::from_secs(5))? {
            return Err(PlatformError::from(io::Error::new(
                io::ErrorKind::TimedOut,
                "the confirmed daemon did not exit",
            ))
            .into());
        }
        Ok(())
    }

    /// The pinned daemon.
    pub(crate) fn process(&self) -> io::Result<&PinnedProcess> {
        self.process
            .as_ref()
            .ok_or_else(|| io::Error::other("the inert restart fixture names no process"))
    }
}

fn daemon_pidfd_from_lock(
    lock: &mut File,
    paths: &RuntimePaths,
) -> Result<Option<PinnedProcess>, PlatformError> {
    validate_lock_file(&paths.lock, &lock.metadata()?, current_uid())?;
    // Check ownership before trusting metadata: a crashed writer can leave a
    // truncated lock file, but an unheld flock proves no daemon can be using it.
    // SAFETY: lock owns a live descriptor and flock takes scalar values.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        let recovery = recover_stale_socket_under_current_lock(lock, paths);
        // SAFETY: this descriptor owns the lock acquired above.
        let _ = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_UN) };
        recovery?;
        return Ok(None);
    }
    let lock_error = io::Error::last_os_error();
    if lock_error.kind() != io::ErrorKind::WouldBlock {
        return Err(lock_error.into());
    }
    let stored: StoredLockMetadata = {
        let mut retried = false;
        loop {
            let publish = read_owner_publish_guard(&paths.lock)?;
            let result = if instance::exclusive_lock_is_held(lock)? {
                Some(read_lock_metadata_while_held(lock))
            } else {
                None
            };
            drop(publish);
            match result {
                Some(Ok(stored)) => break stored,
                other => {
                    // SAFETY: lock owns a live descriptor and flock takes scalar values.
                    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0
                    {
                        let recovery = recover_stale_socket_under_current_lock(lock, paths);
                        // SAFETY: this descriptor owns the lock acquired above.
                        let _ = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_UN) };
                        recovery?;
                        return Ok(None);
                    }
                    let retry_error = io::Error::last_os_error();
                    if retry_error.kind() != io::ErrorKind::WouldBlock {
                        return Err(retry_error.into());
                    }
                    match other {
                        Some(Err(error)) => return Err(error),
                        None if !retried => retried = true,
                        None => {
                            return Err(io::Error::other(
                                "daemon lock ownership changed while reading metadata",
                            )
                            .into());
                        }
                        Some(Ok(_)) => unreachable!(),
                    }
                }
            }
        }
    };
    open_daemon_pidfd_or_recover(lock, paths, stored.pid)
}

fn open_daemon_pidfd_or_recover(
    lock: &File,
    paths: &RuntimePaths,
    pid: u32,
) -> Result<Option<PinnedProcess>, PlatformError> {
    match open_validated_pidfd(lock, pid) {
        Ok(pidfd) => Ok(Some(pidfd)),
        Err(validation_error) => {
            // A dead daemon can leave both metadata files behind. Only remove
            // its socket after taking the same exclusive lock a live daemon
            // must hold; otherwise preserve the validation failure.
            // SAFETY: lock owns a live descriptor and flock takes scalar values.
            if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
                return Err(validation_error.into());
            }
            let recovery = recover_stale_socket_under_current_lock(lock, paths);
            // SAFETY: this descriptor still owns the lock acquired above.
            let _ = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_UN) };
            recovery?;
            Ok(None)
        }
    }
}

/// Pins the recorded daemon and proves it is this user's process holding the
/// validated lock file open. The pin is taken before the proof, so a pid
/// reused after it cannot inherit the answer.
fn open_validated_pidfd(lock: &File, pid: u32) -> io::Result<PinnedProcess> {
    if pid <= 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid daemon PID",
        ));
    }
    let process = PinnedProcess::open(pid)?;
    if process.uid()? != current_uid() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "daemon PID belongs to another user",
        ));
    }
    if !process.holds_open(&lock.metadata()?)? {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "daemon PID does not own the validated lock file",
        ));
    }
    Ok(process)
}

fn prepare_runtime_directory(path: &Path) -> Result<(), PlatformError> {
    let directory = match open_runtime_directory(path) {
        Ok(directory) => directory,
        Err(PlatformError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
            let mut builder = DirBuilder::new();
            if let Err(error) = builder.mode(PRIVATE_DIRECTORY_MODE).create(path)
                && error.kind() != io::ErrorKind::AlreadyExists
            {
                return Err(error.into());
            }
            open_runtime_directory(path)?
        }
        Err(error) => return Err(error),
    };

    let effective_uid = current_uid();
    validate_runtime_directory(path, &directory.metadata()?, effective_uid)?;
    crate::fs_safety::set_directory_permissions(&directory, PRIVATE_DIRECTORY_MODE)?;
    if !directory.is_current() {
        return Err(PlatformError::UnsafeRuntimeDirectory {
            path: path.to_owned(),
        });
    }
    Ok(())
}

fn open_runtime_directory(path: &Path) -> Result<crate::fs_safety::Root, PlatformError> {
    crate::fs_safety::Root::open_local(path).map_err(|error| {
        if crate::fs_safety::names_no_directory(&error) {
            PlatformError::UnsafeRuntimeDirectory {
                path: path.to_owned(),
            }
        } else {
            error.into()
        }
    })
}

fn validate_runtime_directory(
    path: &Path,
    metadata: &fs::Metadata,
    effective_uid: u32,
) -> Result<(), PlatformError> {
    if !metadata.is_dir() {
        return Err(PlatformError::UnsafeRuntimeDirectory {
            path: path.to_owned(),
        });
    }
    validate_owner(path, metadata, effective_uid)
}

fn validate_lock_file(
    path: &Path,
    metadata: &fs::Metadata,
    effective_uid: u32,
) -> Result<(), PlatformError> {
    if !metadata.is_file() {
        return Err(PlatformError::UnsafeLockPath {
            path: path.to_owned(),
        });
    }
    validate_owner(path, metadata, effective_uid)?;
    if metadata.nlink() != 1 {
        return Err(PlatformError::UnsafeLockLinkCount {
            path: path.to_owned(),
            links: metadata.nlink(),
        });
    }
    Ok(())
}

fn validate_owner(
    path: &Path,
    metadata: &fs::Metadata,
    effective_uid: u32,
) -> Result<(), PlatformError> {
    if metadata.uid() != effective_uid {
        return Err(PlatformError::WrongRuntimeOwner {
            path: path.to_owned(),
        });
    }
    Ok(())
}

/// Read-only check used when no lock file exists: verifies no live daemon is
/// listening on `path` without mutating the filesystem (locked stale-socket
/// cleanup happens when starting the daemon or holding the current lock).
fn verify_no_socket_running(path: &Path) -> Result<(), PlatformError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if !metadata.file_type().is_socket() {
        return Err(PlatformError::UnsafeSocketPath {
            path: path.to_owned(),
        });
    }
    if crate::descriptor::connect_settled(path).is_ok() {
        return Err(PlatformError::AlreadyRunning {
            path: path.to_owned(),
        });
    }
    Ok(())
}

/// Remove a stale socket only while `lock` holds the exclusive flock and still
/// names the current lock inode on disk. If the lock path was removed or
/// replaced by another inode, leave the socket untouched for the new owner.
fn recover_stale_socket_under_current_lock(
    lock: &File,
    paths: &RuntimePaths,
) -> Result<(), PlatformError> {
    let held = lock.metadata()?;
    let named = match fs::symlink_metadata(&paths.lock) {
        Ok(named) => named,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if !named.is_file() || (held.dev(), held.ino()) != (named.dev(), named.ino()) {
        return Ok(());
    }
    recover_stale_socket(&paths.socket)
}

fn recover_stale_socket(path: &Path) -> Result<(), PlatformError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if !metadata.file_type().is_socket() {
        return Err(PlatformError::UnsafeSocketPath {
            path: path.to_owned(),
        });
    }
    if crate::descriptor::connect_settled(path).is_ok() {
        return Err(PlatformError::AlreadyRunning {
            path: path.to_owned(),
        });
    }
    fs::remove_file(path)?;
    Ok(())
}

/// Called only in a child's pre-exec hook. Long-lived sibling processes must
/// not retain installer assets, update leases, or other inherited descriptors.
#[cfg(target_os = "linux")]
pub fn seal_inherited_descriptors() -> io::Result<()> {
    // SAFETY: close_range takes scalar bounds and only changes descriptor flags.
    if unsafe { libc::close_range(3, u32::MAX, libc::CLOSE_RANGE_CLOEXEC as libc::c_int) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Called only in a child's pre-exec hook. Long-lived sibling processes must
/// not retain installer assets, update leases, or other inherited descriptors.
///
/// Darwin has no `close_range`. Between fork and exec only async-signal-safe
/// calls are allowed and nothing may allocate, so the kernel lists this
/// process's open descriptors into a buffer on the stack, and each is marked
/// close-on-exec. A list that may have been cut short falls back to marking
/// every number below the highest descriptor limit the process has run with:
/// an earlier hook may already have lowered the limit for the child, which
/// leaves descriptors numbered above it open.
#[cfg(target_os = "macos")]
pub fn seal_inherited_descriptors() -> io::Result<()> {
    const LISTED: usize = 4096;
    let mut listed = [libc::proc_fdinfo {
        proc_fd: 0,
        proc_fdtype: 0,
    }; LISTED];
    let room = std::mem::size_of_val(&listed);
    // SAFETY: the buffer is writable and exactly `room` bytes long; the call
    // only fills it and answers how many bytes it wrote.
    let written = unsafe {
        libc::proc_pidinfo(
            libc::getpid(),
            libc::PROC_PIDLISTFDS,
            0,
            listed.as_mut_ptr().cast(),
            room as libc::c_int,
        )
    };
    match usize::try_from(written) {
        Ok(written) if written > 0 && written < room => {
            let count = written / std::mem::size_of::<libc::proc_fdinfo>();
            listed[..count]
                .iter()
                .filter(|entry| entry.proc_fd > 2)
                .try_for_each(|entry| close_on_exec(entry.proc_fd))
        }
        _ => {
            // SAFETY: getdtablesize has no preconditions.
            let limit = unsafe { libc::getdtablesize() };
            // A pre-exec hook may have lowered the limit below one this
            // process raised and still holds descriptors under.
            let limit = limit.max(crate::descriptor_limit::highest());
            (3..limit).try_for_each(close_on_exec)
        }
    }
}

/// Marks `descriptor` close-on-exec; a number not in use is left alone.
#[cfg(target_os = "macos")]
fn close_on_exec(descriptor: libc::c_int) -> io::Result<()> {
    // SAFETY: fcntl takes scalar arguments; an unused number answers EBADF.
    if unsafe { libc::fcntl(descriptor, libc::F_SETFD, libc::FD_CLOEXEC) } != 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EBADF) {
            return Err(error);
        }
    }
    Ok(())
}

#[doc(hidden)]
#[cfg(feature = "host")]
pub fn new_host_session_proof() -> io::Result<crate::model::HostSessionProof> {
    Ok(crate::model::HostSessionProof {
        host_session_id: crate::model::HostSessionId::new(uuid::Uuid::new_v4().to_string()),
        boot_id: read_boot_id()?,
        host_incarnation: crate::model::HostIncarnation::new(uuid::Uuid::new_v4().to_string()),
    })
}

#[cfg(feature = "host")]
pub fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    crate::pinned_process::peer_uid(stream)
}

pub fn read_boot_id() -> io::Result<BootId> {
    static CACHED: std::sync::OnceLock<BootId> = std::sync::OnceLock::new();
    if let Some(boot) = CACHED.get() {
        return Ok(boot.clone());
    }
    let value = kernel_boot_id()?;
    let value = value.trim();
    if value.is_empty() || value.len() > 128 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "kernel boot ID is empty or implausibly long",
        ));
    }
    let boot = BootId::new(value);
    let _ = CACHED.set(boot.clone());
    Ok(boot)
}

/// The kernel's identifier for the current boot, which changes on every boot.
#[cfg(target_os = "linux")]
fn kernel_boot_id() -> io::Result<String> {
    fs::read_to_string("/proc/sys/kernel/random/boot_id")
}

/// The kernel's identifier for the current boot: Darwin's `kern.bootsessionuuid`,
/// a UUID drawn afresh on every boot, like Linux's `boot_id`.
#[cfg(target_os = "macos")]
fn kernel_boot_id() -> io::Result<String> {
    let mut buffer = [0_u8; 64];
    let mut length = buffer.len();
    // SAFETY: the name is NUL-terminated, the output buffer and its length are
    // writable and agree, and no new value is supplied.
    if unsafe {
        libc::sysctlbyname(
            c"kern.bootsessionuuid".as_ptr(),
            buffer.as_mut_ptr().cast(),
            &mut length,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    let value = buffer[..length.min(buffer.len())]
        .split(|byte| *byte == 0)
        .next()
        .unwrap_or_default();
    String::from_utf8(value.to_vec())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "kernel boot ID is not UTF-8"))
}

#[cfg(feature = "host")]
extern "C" fn request_termination(_signal: c_int) {
    // Before anything that lets the daemon end.
    supervision::SERVICE.leave();
    TERMINATION_REQUESTED.store(true, Ordering::Release);
    TERMINATION_EDGE.store(true, Ordering::Release);
    let fd = WAKEUP_FD.load(Ordering::Acquire);
    if fd >= 0 {
        // Writing here rather than relying on EINTR is what closes the race
        // where the signal arrives after the accept loop has read the
        // termination flag but before it blocks in poll.
        wake_from_signal(fd);
    }
}

/// Writes one wakeup byte from a signal handler. The descriptor must stay open
/// for the call; the signal wakeup's belongs to a static that is never dropped,
/// so it can neither be closed nor recycled.
#[cfg(feature = "host")]
fn wake_from_signal(fd: c_int) {
    let byte = 0_u8;
    // A full socket fails with EAGAIN. Keep that from replacing the errno the
    // interrupted code is about to read.
    let saved = errno::errno();
    // SAFETY: write is async-signal-safe, the buffer is one live byte, and the
    // caller keeps the descriptor open.
    unsafe {
        let _ = libc::write(fd, (&raw const byte).cast(), 1);
    }
    errno::set_errno(saved);
}

#[cfg(feature = "host")]
pub fn install_signal_handlers() -> io::Result<()> {
    // The handler writes to the wakeup pipe, so the pipe must exist first.
    wakeup()?;
    // SAFETY: zero initialization plus an empty mask forms a valid sigaction.
    // request_termination is async-signal-safe because it only stores into
    // lock-free atomics and writes to descriptors that outlive the process,
    // and the constants are valid POSIX signals.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        libc::sigemptyset(&mut action.sa_mask);
        action.sa_sigaction = request_termination as *const () as libc::sighandler_t;
        // Restart interrupted system calls, as signal() did on glibc and
        // Darwin. The wait is woken by the wakeup byte, whether or not the
        // signal also interrupts it.
        action.sa_flags = libc::SA_RESTART;
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            let mut current: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(signal, std::ptr::null(), &mut current) == -1 {
                return Err(io::Error::last_os_error());
            }
            // One started to outlive its terminal goes on ignoring that it closed.
            if signal == libc::SIGHUP && current.sa_sigaction == libc::SIG_IGN {
                continue;
            }
            if libc::sigaction(signal, &action, std::ptr::null_mut()) == -1 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

#[cfg(feature = "host")]
pub fn termination_requested() -> bool {
    TERMINATION_REQUESTED.load(Ordering::Acquire)
}

/// Consume the signal edge without clearing the shutdown latch used by startup.
#[cfg(feature = "host")]
pub fn take_termination_edge() -> bool {
    TERMINATION_EDGE.swap(false, Ordering::AcqRel)
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn shut_down_test_listener(listener: std::os::unix::net::UnixListener) {
    // Concurrent tests may fork before CLOEXEC closes an inherited copy.
    // Shut down the shared socket so every retained descriptor refuses connections.
    // SAFETY: the listener owns this live socket descriptor.
    #[cfg(target_os = "linux")]
    assert_eq!(
        unsafe { libc::shutdown(listener.as_raw_fd(), libc::SHUT_RDWR) },
        0
    );
    // XNU shuts down only connected sockets and answers ENOTCONN for a
    // listener, so Darwin can only close it. Most spawns there use
    // posix_spawn, which inherits no close-on-exec copy; a concurrent
    // fork-and-exec spawn can still hold one until its exec.
    #[cfg(target_os = "macos")]
    drop(listener);
}

/// Run a lease or listener fixture without other tests forking beside it.
/// A concurrent fork can retain even a CLOEXEC copy until exec.
/// LeaseHandoff closes without LOCK_UN because a successor can share its
/// description, and Darwin listeners have no shared shutdown operation.
#[cfg(test)]
pub(crate) fn isolated_handoff_coordinator() -> bool {
    use std::os::unix::process::CommandExt;
    use std::process::Command;

    const COORDINATOR: &str = "CAGENTS_TEST_HANDOFF_COORDINATOR";
    if env::var_os(COORDINATOR).is_some() {
        return true;
    }
    let test = std::thread::current().name().unwrap().to_owned();
    let mut command = Command::new(env::current_exe().unwrap());
    command
        .args(["--exact", &test, "--nocapture", "--test-threads=1"])
        .env(COORDINATOR, "1");
    // SAFETY: only descriptor syscalls after fork. The coordinator creates
    // its own lease after exec and needs no inherited fixture descriptors.
    unsafe { command.pre_exec(seal_inherited_descriptors) };
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed"));
    false
}

#[cfg(test)]
mod tests;
