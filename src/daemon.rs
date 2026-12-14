#[cfg(feature = "host")]
pub mod adopted_orphans;
#[cfg(feature = "host")]
pub mod child_events;
#[cfg(feature = "host")]
pub mod child_reaper;
#[cfg(all(feature = "host", target_os = "macos"))]
pub mod descendants;
/// The exact-process pin the daemon waits on and signals, which no process
/// that later takes its pid can stand in for.
pub use crate::pinned_process::PinnedProcess;
/// What the kernel reports for the other end of a local socket.
pub use crate::pinned_process::{PeerCredentials, peer_credentials};
#[cfg(any(feature = "host", feature = "ui"))]
pub mod codex_temp;
pub mod holder_registry;
pub mod hosting;
pub mod lease_handoff;
#[cfg(feature = "host")]
pub mod lost_processes;
#[cfg(feature = "host")]
pub mod owned_children;
#[cfg(feature = "host")]
mod peer_scope;
#[cfg(feature = "host")]
pub use peer_scope::peer_requires_session_authority;
#[cfg(all(feature = "host", target_os = "linux"))]
pub use peer_scope::{HostedAncestry, hosted_ancestry};
#[cfg(feature = "host")]
pub mod process_scope;
#[doc(hidden)]
pub mod standby;

use std::{
    env,
    ffi::c_int,
    fs::{self, File, OpenOptions},
    io::{self, Seek, SeekFrom},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};

#[cfg(any(feature = "host", feature = "test-support"))]
use std::{
    fs::DirBuilder,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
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
#[cfg(any(feature = "host", target_os = "macos", feature = "test-support"))]
use serde::Serialize;
use thiserror::Error;

use crate::model::{BootId, HostSessionProof};
pub use crate::user_runtime::current_uid;
use crate::{instance, terminal_ipc::SOCKET_FILE_NAME};

#[cfg(any(feature = "host", feature = "test-support"))]
const PRIVATE_DIRECTORY_MODE: u32 = 0o700;
// Development seeding opens the daemon lock too, outside the host build.
#[cfg(any(
    feature = "host",
    test,
    debug_assertions,
    feature = "development",
    feature = "test-support"
))]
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
    #[cfg(any(feature = "host", feature = "test-support"))]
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

/// The daemon's exclusive lease on its instance, released when dropped.
#[doc(hidden)]
pub struct HostLease {
    socket_path: PathBuf,
    lock: File,
    shared_handoff: bool,
    _store_maintenance: Option<crate::instance::OwnedLock>,
}

impl HostLease {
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
            inherited,
            before_write,
            lease_taker_exited,
            |_| std::thread::sleep(PREDECESSOR_COPY_POLL),
        )
    }

    #[cfg(any(feature = "host", feature = "test-support"))]
    fn acquire_with_copy_observation(
        paths: &RuntimePaths,
        proof: &HostSessionProof,
        inherited: Option<File>,
        before_write: impl FnOnce(&File, &[u8]) -> io::Result<()>,
        taker_exited: impl Fn(&File) -> bool,
        mut wait: impl FnMut(LeaseWait),
    ) -> Result<Self, PlatformError> {
        prepare_runtime_directory(&paths.directory)?;
        let shared_handoff = inherited.is_some();
        let mut inherited = inherited;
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
        let (lock, _maintenance) = loop {
            // Sharing the inventory description must not let startup publish
            // its PID while the updater is reading or converting the stopped
            // store. A wait releases it, so maintenance is not held off.
            let maintenance = store_maintenance_guard(paths)?;
            let lock = if let Some(lock) = inherited.take() {
                lease_handoff::validate_inherited(&lock, paths)?;
                lock
            } else {
                OpenOptions::new()
                    .create(true)
                    .read(true)
                    .write(true)
                    // Do not erase a live daemon's metadata before the lock is
                    // acquired. The writer truncates after exclusive ownership
                    // is proven.
                    .truncate(false)
                    .mode(PRIVATE_FILE_MODE)
                    .custom_flags(LOCK_OPEN_FLAGS)
                    .open(&paths.lock)?
            };
            validate_lock_file(&paths.lock, &lock.metadata()?, current_uid())?;
            // Adoption must not let the inventory lease escape into providers
            // or terminals even when a caller supplies a descriptor without
            // CLOEXEC.
            if unsafe { libc::fcntl(lock.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
                return Err(io::Error::last_os_error().into());
            }
            lock.set_permissions(fs::Permissions::from_mode(PRIVATE_FILE_MODE))?;
            let waiting = match try_inventory_lease(&lock, || {
                !shared_handoff && copies_closing(&lock, false)
            })? {
                InventoryLeaseAttempt::Acquired => break (lock, maintenance),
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
            drop((lock, maintenance));
            wait(waiting);
        };
        // Holding the lease, only the predecessor's copies can still listen.
        loop {
            match recover_stale_socket(&paths.socket) {
                Err(PlatformError::AlreadyRunning { .. }) if copies_closing(&lock, true) => {
                    wait(LeaseWait::InheritedListener);
                }
                result => break result?,
            }
        }
        let record = lock_owner_bytes(std::process::id(), proof)?;
        before_write(&lock, &record)?;
        #[cfg(all(feature = "host", any(test, target_os = "macos")))]
        if !shared_handoff
            && let Some(runtime) = previous_boot_runtime(paths, &lock, &proof.boot_id)
        {
            holder_registry::retire_previous_boot(&runtime);
        }
        write_lock_owner_bytes(&lock, &record)?;
        Ok(Self {
            socket_path: paths.socket.clone(),
            lock,
            shared_handoff,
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
            _store_maintenance: None,
        })
    }

    /// Holds the daemon's exclusive inventory lease without claiming a serving
    /// incarnation. Used only by explicit checkpoint maintenance while stopped.
    pub(crate) fn acquire_for_maintenance(paths: &RuntimePaths) -> Result<Self, PlatformError> {
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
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
            _store_maintenance: None,
        })
    }
}

#[cfg(feature = "host")]
impl HostLease {
    /// [`Self::acquire_for_maintenance`] for shared-model store maintenance,
    /// which may run when no daemon has started since the runtime directory
    /// was cleared: creates the lock file a daemon would, without metadata, so
    /// a status check still sees no daemon.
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
                _store_maintenance: Some(maintenance),
            });
        }
        // flock belongs to an open file description, so closing this one
        // cannot release a lock another holds.
        drop(
            OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(false)
                .mode(PRIVATE_FILE_MODE)
                .custom_flags(LOCK_OPEN_FLAGS)
                .open(&paths.lock)?,
        );
        let mut lease = Self::acquire_for_maintenance(paths)?;
        lease._store_maintenance = Some(maintenance);
        Ok(lease)
    }
}

/// Independent open descriptions serialize store work with inherited lease
/// adoption. Startup holds this only until its live PID has been published;
/// maintenance holds it until the store operation has finished.
#[cfg(any(feature = "host", feature = "test-support"))]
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

#[cfg(any(feature = "host", target_os = "macos", feature = "test-support"))]
#[derive(Serialize)]
struct LockMetadata<'a> {
    pid: u32,
    proof: &'a HostSessionProof,
}

#[cfg(any(feature = "host", target_os = "macos", feature = "test-support"))]
pub(crate) fn lock_owner_bytes(pid: u32, proof: &HostSessionProof) -> io::Result<Vec<u8>> {
    let mut record = serde_json::to_vec(&LockMetadata { pid, proof })?;
    record.push(b'\n');
    Ok(record)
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

/// Distinguish a live daemon process from an updater's retained reservation.
/// A successful handshake establishes serving readiness separately; a live
/// process still holding the recorded descriptor can be starting or stopping.
pub fn daemon_process_alive_at(paths: &RuntimePaths) -> Result<bool, PlatformError> {
    if !HostLease::is_held(paths)? {
        return Ok(false);
    }
    let lock = match OpenOptions::new()
        .read(true)
        .custom_flags(LOCK_OPEN_FLAGS | libc::O_CLOEXEC)
        .open(&paths.lock)
    {
        Ok(lock) => lock,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    validate_lock_file(&paths.lock, &lock.metadata()?, current_uid())?;
    let stored: StoredLockMetadata = read_lock_metadata(&lock)?;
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
    let mut lock = match OpenOptions::new()
        .read(true)
        .custom_flags(LOCK_OPEN_FLAGS)
        .open(&paths.lock)
    {
        Ok(lock) => lock,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let Some(process) = daemon_pidfd_from_lock(&mut lock, paths)? else {
        return Ok(None);
    };
    // The pinned owner answers for itself, so a successor to its pid cannot.
    Ok(Some(process.executable()?))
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

    let lock = OpenOptions::new()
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
    let metadata: RecoveryMetadata = read_lock_metadata(&lock)?;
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
            recover_stale_socket(&paths.socket)?;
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
    let recovered = (|| {
        let held = lock.metadata()?;
        let named = match fs::symlink_metadata(&paths.lock) {
            Ok(named) => named,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        if (held.dev(), held.ino()) != (named.dev(), named.ino()) {
            return Ok(());
        }
        recover_stale_socket(&paths.socket)
    })();
    // SAFETY: this descriptor owns the lock acquired above.
    let _ = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_UN) };
    recovered
}

/// A confirmation pins the process before it is displayed. A successor cannot
/// inherit the person's approval merely by acquiring the same lock pathname.
#[cfg(feature = "ui")]
#[derive(Debug)]
pub struct RestartTarget {
    /// `None` only for the inert UI fixture, which can name no process.
    process: Option<PinnedProcess>,
    proof: HostSessionProof,
}

#[cfg(feature = "ui")]
pub fn restart_target() -> Result<RestartTarget, PlatformError> {
    restart_target_at(&RuntimePaths::discover()?)
}

#[cfg(feature = "ui")]
fn restart_target_at(paths: &RuntimePaths) -> Result<RestartTarget, PlatformError> {
    #[derive(Deserialize)]
    struct Metadata {
        pid: u32,
        proof: HostSessionProof,
    }
    let mut lock = OpenOptions::new()
        .read(true)
        .custom_flags(LOCK_OPEN_FLAGS)
        .open(&paths.lock)?;
    let _discovered = daemon_pidfd_from_lock(&mut lock, paths)?
        .ok_or_else(|| io::Error::other("the daemon has already stopped"))?;
    lock.seek(SeekFrom::Start(0))?;
    let metadata: Metadata = read_lock_metadata(&mut lock)?;
    let process = open_validated_pidfd(&lock, metadata.pid)?;
    if lease_owner(&paths.lock, &metadata.proof)? != metadata.pid {
        return Err(io::Error::other("daemon ownership changed while opening confirmation").into());
    }
    Ok(RestartTarget {
        process: Some(process),
        proof: metadata.proof,
    })
}

#[cfg(feature = "ui")]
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
        let process = self
            .process
            .as_ref()
            .ok_or_else(|| io::Error::other("the inert restart fixture names no process"))?;
        lease_owner(&paths.lock, &self.proof)?;
        process.signal(libc::SIGTERM)?;
        if !process.wait_for_exit(grace)? {
            // If ownership changed during the wait, do not kill anything on
            // behalf of an obsolete confirmation.
            lease_owner(&paths.lock, &self.proof)?;
            process.signal(libc::SIGKILL)?;
            if !process.wait_for_exit(std::time::Duration::from_secs(5))? {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the confirmed daemon did not exit",
                )
                .into());
            }
        }
        Ok(())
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
        let recovery = recover_stale_socket(&paths.socket);
        // SAFETY: this descriptor owns the lock acquired above.
        let _ = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_UN) };
        recovery?;
        return Ok(None);
    }
    let lock_error = io::Error::last_os_error();
    if lock_error.kind() != io::ErrorKind::WouldBlock {
        return Err(lock_error.into());
    }
    lock.seek(SeekFrom::Start(0))?;
    let stored: StoredLockMetadata = read_lock_metadata(&mut *lock)?;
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
            recover_stale_socket(&paths.socket)?;
            // SAFETY: this descriptor still owns the lock acquired above.
            let _ = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_UN) };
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

#[cfg(any(feature = "host", feature = "test-support"))]
fn prepare_runtime_directory(path: &Path) -> Result<(), PlatformError> {
    match fs::symlink_metadata(path) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let mut builder = DirBuilder::new();
            builder.mode(PRIVATE_DIRECTORY_MODE).create(path)?;
        }
        Err(error) => return Err(error.into()),
    }

    let metadata = fs::symlink_metadata(path)?;
    let effective_uid = current_uid();
    validate_runtime_directory(path, &metadata, effective_uid)?;
    fs::set_permissions(path, fs::Permissions::from_mode(PRIVATE_DIRECTORY_MODE))?;
    validate_runtime_directory(path, &fs::symlink_metadata(path)?, effective_uid)
}

#[cfg(any(feature = "host", feature = "test-support"))]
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
    let value = kernel_boot_id()?;
    let value = value.trim();
    if value.is_empty() || value.len() > 128 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "kernel boot ID is empty or implausibly long",
        ));
    }
    Ok(BootId::new(value))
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
    // lock-free atomics and writes a byte to a descriptor that outlives the
    // process, and both constants are valid POSIX signals.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        libc::sigemptyset(&mut action.sa_mask);
        action.sa_sigaction = request_termination as *const () as libc::sighandler_t;
        // Restart interrupted system calls, as signal() did on glibc and
        // Darwin. The wait is woken by the wakeup byte, whether or not the
        // signal also interrupts it.
        action.sa_flags = libc::SA_RESTART;
        for signal in [libc::SIGINT, libc::SIGTERM] {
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
mod tests {
    use std::os::unix::fs::PermissionsExt;
    #[cfg(feature = "host")]
    use std::os::unix::fs::symlink;

    use tempfile::tempdir;

    use super::*;
    use crate::model::{HostIncarnation, HostSessionId};

    /// Counts the `read` calls a parser makes, as `read(2)` on a file would.
    struct CountedReads<'a> {
        bytes: &'a [u8],
        reads: usize,
    }

    impl io::Read for CountedReads<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.reads += 1;
            let length = buffer.len().min(self.bytes.len());
            buffer[..length].copy_from_slice(&self.bytes[..length]);
            self.bytes = &self.bytes[length..];
            Ok(length)
        }
    }

    #[test]
    fn lock_metadata_is_read_in_a_few_calls_not_one_per_byte() {
        let lock = br#"{"pid":3238386,"proof":{"host_session_id":"00000000-0000-4000-8000-000000000001","boot_id":"00000000-0000-4000-8000-000000000002","host_incarnation":"00000000-0000-4000-8000-000000000003"}}"#;
        let mut unbuffered = CountedReads {
            bytes: lock,
            reads: 0,
        };
        let parsed: StoredLockMetadata = serde_json::from_reader(&mut unbuffered).unwrap();
        assert_eq!(parsed.pid, 3_238_386);
        assert!(unbuffered.reads > lock.len(), "{}", unbuffered.reads);
        let mut counted = CountedReads {
            bytes: lock,
            reads: 0,
        };
        let parsed: StoredLockMetadata = read_lock_metadata(&mut counted).unwrap();
        assert_eq!(parsed.pid, 3_238_386);
        assert!(counted.reads <= 3, "{}", counted.reads);
        // Trailing data is refused, as from_reader refuses it.
        let trailing = CountedReads {
            bytes: br#"{"pid":7} x"#,
            reads: 0,
        };
        assert!(read_lock_metadata::<StoredLockMetadata>(trailing).is_err());
    }

    #[cfg(feature = "host")]
    #[test]
    fn socket_peer_identity_uses_the_kernel_effective_uid() {
        let (client, server) = UnixStream::pair().unwrap();
        // SAFETY: geteuid has no preconditions. Both sockets are real owned
        // descriptors, so this exercises the credential buffer and length ABI.
        let expected = unsafe { libc::geteuid() };
        assert_eq!(peer_uid(&client).unwrap(), expected);
        assert_eq!(peer_uid(&server).unwrap(), expected);
    }

    #[cfg(all(feature = "host", target_os = "linux"))]
    struct FixturePredecessor(std::process::Child);

    #[cfg(all(feature = "host", target_os = "linux"))]
    impl FixturePredecessor {
        fn reap(&mut self) {
            let status = self.0.wait().expect("reap fixture lease owner");
            assert!(status.success(), "fixture lease owner ended with {status}");
        }
    }

    #[cfg(all(feature = "host", target_os = "linux"))]
    impl Drop for FixturePredecessor {
        fn drop(&mut self) {
            if self.0.try_wait().ok().flatten().is_none() {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
    }

    /// The lease and listener of a daemon that crashed while a child it
    /// forked had not yet execed: the child's copies, held here, of a lease
    /// that the exited daemon took and records. With `taker_alive`, this
    /// process takes the lease instead, as maintenance does.
    #[cfg(all(feature = "host", target_os = "linux"))]
    fn crashed_daemon_copies(
        paths: &RuntimePaths,
        taker_alive: bool,
    ) -> (File, UnixListener, FixturePredecessor) {
        use std::{os::unix::process::CommandExt, process::Command};

        prepare_runtime_directory(&paths.directory).unwrap();
        let lock = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .mode(PRIVATE_FILE_MODE)
            .custom_flags(LOCK_OPEN_FLAGS)
            .open(&paths.lock)
            .unwrap();
        let fd = lock.as_raw_fd();
        let mut owner = Command::new("true");
        if taker_alive {
            // SAFETY: flock receives a live file descriptor and scalar flags.
            let result = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) };
            assert_eq!(
                result,
                0,
                "take fixture lease: {}",
                io::Error::last_os_error()
            );
        } else {
            // SAFETY: flock runs on the inherited description, whose CLOEXEC
            // copy in the child closes at exec. The fixture holds its copy
            // until the scenario releases it.
            unsafe {
                owner.pre_exec(move || {
                    if libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        let owner = FixturePredecessor(owner.spawn().expect("start fixture lease owner"));
        let pid = owner.0.id();
        let original = PinnedProcess::open_unreaped(pid).unwrap();
        assert!(
            original
                .wait_for_exit(std::time::Duration::from_secs(5))
                .unwrap(),
            "the fixture lease owner must exit before the successor starts"
        );
        // Keep the PID pinned by the unreaped child for both the recorded
        // owner check and the kernel's row for its surviving flock.
        write_lock_owner_bytes(&lock, &lock_owner_bytes(pid, &proof()).unwrap()).unwrap();
        // An earlier refusal leaves the previous copies' socket behind.
        let _ = fs::remove_file(&paths.socket);
        (lock, crate::descriptor::bind(&paths.socket).unwrap(), owner)
    }

    #[cfg(all(feature = "host", target_os = "linux"))]
    fn fixture_lock_row(lock: &File) -> String {
        let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", lock.as_raw_fd())).unwrap();
        info.lines()
            .find_map(|line| line.strip_prefix("lock:"))
            .expect("the fixture description retains its flock")
            .to_owned()
    }

    #[cfg(all(feature = "host", target_os = "linux"))]
    fn acquire_with_fixture_lock_row(
        paths: &RuntimePaths,
        row: Option<&str>,
        wait: impl FnMut(LeaseWait),
    ) -> Result<HostLease, PlatformError> {
        HostLease::acquire_with_copy_observation(
            paths,
            &proof(),
            None,
            |_, _| Ok(()),
            |lock| {
                let row = row.expect("a free inventory lease needs no flock observation");
                lease_taker_exited_from(lock.metadata().unwrap().ino(), row)
            },
            wait,
        )
    }

    #[cfg(all(feature = "host", target_os = "linux"))]
    fn refused_at_once(paths: &RuntimePaths, row: &str) {
        assert!(matches!(
            acquire_with_fixture_lock_row(paths, Some(row), |why| {
                panic!("refused lease unexpectedly waited for {why:?}")
            }),
            Err(PlatformError::AlreadyRunning { .. })
        ));
    }

    #[cfg(feature = "host")]
    #[test]
    fn a_lease_released_during_the_owner_check_can_be_acquired() {
        let root = tempdir().unwrap();
        let path = root.path().join("lease");
        let held = instance::owned_lock(&path, libc::LOCK_EX | libc::LOCK_NB).unwrap();
        let contender = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap();

        assert!(matches!(
            try_inventory_lease(&contender, || {
                drop(held);
                false
            }),
            Ok(InventoryLeaseAttempt::Acquired)
        ));
    }

    #[cfg(feature = "host")]
    #[test]
    fn a_shared_observer_delays_admission_without_claiming_the_daemon_lease() {
        let root = tempdir().unwrap();
        let paths = paths(root.path().join("runtime"));
        fs::create_dir(&paths.directory).unwrap();
        let observer = instance::owned_lock(&paths.lock, libc::LOCK_SH | libc::LOCK_NB).unwrap();
        let contender = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&paths.lock)
            .unwrap();

        assert!(!HostLease::is_held(&paths).unwrap());
        assert!(matches!(
            try_inventory_lease(&contender, || false),
            Ok(InventoryLeaseAttempt::SharedProbe)
        ));
        drop(observer);

        assert!(matches!(
            try_inventory_lease(&contender, || false),
            Ok(InventoryLeaseAttempt::Acquired)
        ));
        assert!(HostLease::is_held(&paths).unwrap());
    }

    #[test]
    fn a_runtime_reservation_retries_an_observer_and_refuses_an_exclusive_owner() {
        let root = tempdir().unwrap();
        let path = root.path().join("lease");
        let mut shared = Some(instance::owned_lock(&path, libc::LOCK_SH | libc::LOCK_NB).unwrap());
        let contender = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        assert!(try_reserve_inventory_lease(&contender, |_| drop(shared.take().unwrap())).unwrap());
        assert!(shared.is_none());

        let another = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap();
        assert!(
            !try_reserve_inventory_lease(&another, |_| panic!(
                "an exclusive owner must be refused"
            ))
            .unwrap()
        );
    }

    #[cfg(all(feature = "host", target_os = "linux"))]
    #[test]
    fn a_missing_or_ambiguous_flock_cannot_prove_a_predecessor_exited() {
        let live = std::process::id();
        let hidden = "1: FLOCK ADVISORY WRITE 0 00:16:42 0 EOF";
        assert!(!lease_taker_exited_from(42, ""));
        assert!(!lease_taker_exited_from(43, hidden));
        assert!(lease_taker_exited_from(42, hidden));
        let ambiguous = format!("{hidden}\n2: FLOCK ADVISORY WRITE {live} 00:27:42 0 EOF");
        assert!(!lease_taker_exited_from(42, &ambiguous));
    }

    #[cfg(all(feature = "host", target_os = "linux"))]
    #[test]
    fn a_crashed_daemons_forked_copies_delay_its_successor_instead_of_refusing_it() {
        // A fork from another test could inherit the live maintenance lease
        // and retain it into the next scenario before closing it at exec.
        if !isolated_handoff_coordinator() {
            return;
        }
        let root = tempdir().unwrap();
        let paths = paths(root.path().join("runtime"));

        // Both copies close together at the first proven predecessor wait.
        // Read the exact held description's row. The system-wide listing can
        // skip an entry when other processes change locks between read pages.
        let (lock, listener, mut owner) = crashed_daemon_copies(&paths, false);
        let row = fixture_lock_row(&lock);
        let mut copies = Some((lock, listener));
        let lease = acquire_with_fixture_lock_row(&paths, Some(&row), |why| {
            assert_eq!(why, LeaseWait::InheritedLock);
            drop(copies.take().expect("release the old copies once"));
        })
        .unwrap();
        assert!(copies.is_none());
        assert!(!paths.socket.exists());
        owner.reap();
        drop(lease);

        // The lease's copy closes first while the old listener still accepts.
        let (lock, listener, mut owner) = crashed_daemon_copies(&paths, false);
        drop(lock);
        let mut listener = Some(listener);
        let lease = acquire_with_fixture_lock_row(&paths, None, |why| {
            assert_eq!(why, LeaseWait::InheritedListener);
            drop(listener.take().expect("release the old listener once"));
        })
        .unwrap();
        assert!(listener.is_none());
        assert!(
            !paths.socket.exists(),
            "the stale listener's socket is removed"
        );
        owner.reap();
        drop(lease);

        // A live taker, as maintenance or seeding is, is refused at once
        // even under an exited daemon's record.
        let (lock, listener, mut owner) = crashed_daemon_copies(&paths, true);
        refused_at_once(&paths, &fixture_lock_row(&lock));
        drop((lock, listener));
        owner.reap();

        // So is a lease whose recorded owner still runs, or whose record
        // cannot be read, even when its flock taker has exited.
        let (lock, _listener, mut owner) = crashed_daemon_copies(&paths, false);
        let row = fixture_lock_row(&lock);
        write_lock_owner_bytes(
            &lock,
            &lock_owner_bytes(std::process::id(), &proof()).unwrap(),
        )
        .unwrap();
        refused_at_once(&paths, &row);
        write_lock_owner_bytes(&lock, b"unreadable").unwrap();
        refused_at_once(&paths, &row);
        owner.reap();
    }

    #[cfg(feature = "host")]
    #[test]
    fn lease_handoff_reservation_is_not_a_live_daemon_process() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let paths = RuntimePaths {
            directory: root.path().to_owned(),
            socket: root.path().join("cagentsd.sock"),
            lock: root.path().join("cagentsd.lock"),
        };
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        let lock = OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(&paths.lock)
            .unwrap();
        fs::write(&paths.lock, format!("{{\"pid\":{pid}}}")).unwrap();
        assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) }, 0);
        // Wait for exit without reaping to exercise the zombie case too.
        let process = PinnedProcess::open_unreaped(pid).unwrap();
        assert!(
            process
                .wait_for_exit(std::time::Duration::from_secs(5))
                .unwrap()
        );
        assert!(HostLease::is_held(&paths).unwrap());
        assert!(!daemon_process_alive_at(&paths).unwrap());
        assert!(child.wait().unwrap().success());
        assert!(!daemon_process_alive_at(&paths).unwrap());
    }

    #[cfg(feature = "host")]
    #[test]
    fn a_signal_wakeup_on_a_full_socket_keeps_the_interrupted_errno() {
        // A local channel, so no handler or process signal state is involved.
        let channel = Wakeup::channel().unwrap();
        let mut writer = &channel.writer;
        while io::Write::write(&mut writer, &[0; 4096]).is_ok() {}
        // Some systems refuse a large write while still taking a small one.
        let full = loop {
            if let Err(error) = io::Write::write(&mut writer, &[0]) {
                break error;
            }
        };
        assert_eq!(full.kind(), io::ErrorKind::WouldBlock);
        errno::set_errno(errno::Errno(libc::EINTR));
        wake_from_signal(channel.writer.as_raw_fd());
        assert_eq!(errno::errno().0, libc::EINTR);
    }

    #[cfg(feature = "host")]
    #[test]
    fn local_wakeup_interrupts_idle_poll_drains_and_accepts_socket_activity() {
        use std::{
            sync::{Arc, mpsc},
            time::Duration,
        };
        let directory = tempdir().unwrap();
        let path = directory.path().join("activity.sock");
        let listener = crate::descriptor::bind(&path).unwrap();
        // Unlike the global signal channel, this local test channel never
        // publishes a descriptor to a handler or mutates process signal state.
        let channel = Arc::new(Wakeup::channel().unwrap());
        let owned_channel = channel.clone();
        let (started_tx, started_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            let result = wait_for_activity_with(&listener, &owned_channel);
            done_tx.send(result).unwrap();
            listener
        });
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(
            matches!(
                done_rx.recv_timeout(Duration::from_millis(20)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ),
            "an idle listener must wait for a real wakeup or socket activity"
        );
        channel.wake();
        done_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .unwrap();
        let listener = worker.join().unwrap();
        let mut descriptor = libc::pollfd {
            fd: channel.reader.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: this live descriptor is owned by channel throughout poll.
        assert_eq!(
            unsafe { libc::poll(&mut descriptor, 1, 0) },
            0,
            "the delivered wakeup must be drained rather than causing idle spin"
        );
        let _client = UnixStream::connect(&path).unwrap();
        wait_for_activity_with(&listener, &channel).unwrap();
        let _accepted = crate::descriptor::accept(&listener).unwrap();
    }

    #[cfg(feature = "host")]
    struct ActivityWaitChild {
        child: std::process::Child,
        original: Arc<PinnedProcess>,
    }

    #[cfg(feature = "host")]
    impl ActivityWaitChild {
        fn start() -> Self {
            use std::process::Stdio;
            let mut child = std::process::Command::new("/bin/sh")
                .args(["-c", "IFS= read -r release"])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            // The original is still our unreaped Child and waits on its own
            // stdin. Capture once, before any release; never reopen a saved PID.
            let original = match crate::pinned_process::PinnedChild::of(&child) {
                Ok(pin) => pin.into_process(),
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("capture original activity child: {error}");
                }
            };
            Self {
                child,
                original: Arc::new(original),
            }
        }

        fn finish(&mut self) {
            use std::time::Duration;
            self.child
                .stdin
                .take()
                .unwrap()
                .write_all(b"release\n")
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                if let Some(status) = self.child.try_wait().unwrap() {
                    assert!(status.success());
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "original activity child did not exit"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    #[cfg(feature = "host")]
    impl Drop for ActivityWaitChild {
        fn drop(&mut self) {
            // Failure-only cleanup acts on the original owned Child; normal
            // completion was consumed by try_wait above and sends no signal.
            if !matches!(self.child.try_wait(), Ok(Some(_))) {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }
    }

    #[cfg(feature = "host")]
    #[test]
    fn lifecycle_activity_wait_observes_absolute_deadline_without_other_activity() {
        use std::{sync::mpsc, time::Duration};
        let directory = tempdir().unwrap();
        let listener = crate::descriptor::bind(directory.path().join("deadline.sock")).unwrap();
        let channel = Arc::new(Wakeup::channel().unwrap());
        let owned_channel = channel.clone();
        let (sent, received) = mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let start = Instant::now();
            let deadline = start + Duration::from_millis(80);
            let result =
                wait_for_activity_until_with(Some(&listener), &owned_channel, Some(deadline), &[]);
            sent.send((result, start, deadline, Instant::now()))
                .unwrap();
        });
        let outcome = received.recv_timeout(Duration::from_secs(2));
        if outcome.is_err() {
            channel.wake(); // bounded cleanup is not a successful deadline
        }
        waiter.join().unwrap();
        let (result, start, deadline, finished) =
            outcome.expect("absolute deadline did not return");
        result.unwrap();
        assert!(
            finished >= deadline,
            "millisecond truncation returned before the absolute boundary"
        );
        assert!(finished.duration_since(start) >= Duration::from_millis(80));
        let mut wake = libc::pollfd {
            fd: channel.reader.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(
            unsafe { libc::poll(&mut wake, 1, 0) },
            0,
            "the deadline itself did not enqueue a periodic wake"
        );
    }

    #[cfg(feature = "host")]
    #[test]
    fn lifecycle_activity_wait_wakes_on_original_holder_exit_with_quiet_listener_and_wake() {
        use std::{sync::mpsc, time::Duration};
        let directory = tempdir().unwrap();
        let listener = crate::descriptor::bind(directory.path().join("holder.sock")).unwrap();
        let inspect_listener = listener.try_clone().unwrap();
        let channel = Arc::new(Wakeup::channel().unwrap());
        let owned_channel = channel.clone();
        let mut child = ActivityWaitChild::start();
        let original = child.original.clone();
        let (started, ready) = mpsc::channel();
        let (sent, received) = mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let holders = [original];
            started.send(()).unwrap();
            let result =
                wait_for_activity_until_with(Some(&listener), &owned_channel, None, &holders);
            sent.send(result).unwrap();
        });
        ready.recv_timeout(Duration::from_secs(2)).unwrap();
        let early = received.recv_timeout(Duration::from_millis(30));
        let returned_early = early.is_ok();
        child.finish();
        let outcome = if early.is_err() {
            received.recv_timeout(Duration::from_secs(2))
        } else {
            early
        };
        if outcome.is_err() {
            channel.wake();
        }
        waiter.join().unwrap();
        assert!(
            !returned_early,
            "wait returned while the original was still live"
        );
        outcome
            .expect("exact original exit did not wake wait")
            .unwrap();
        // Neither private source could have produced the returned event. The
        // same held pidfd is readable after actual exit/reaping, without new PID lookup.
        let mut quiet = [
            libc::pollfd {
                fd: inspect_listener.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: channel.reader.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        assert_eq!(
            unsafe { libc::poll(quiet.as_mut_ptr(), quiet.len() as _, 0) },
            0
        );
        assert!(child.original.exited().unwrap());
    }

    #[cfg(feature = "host")]
    #[test]
    fn lifecycle_activity_wait_preserves_local_wake_with_pending_holder_and_deadline() {
        use std::{sync::mpsc, time::Duration};
        let directory = tempdir().unwrap();
        let listener = crate::descriptor::bind(directory.path().join("wake-holder.sock")).unwrap();
        let channel = Arc::new(Wakeup::channel().unwrap());
        let owned_channel = channel.clone();
        let mut child = ActivityWaitChild::start();
        let original = child.original.clone();
        let (started, ready) = mpsc::channel();
        let (sent, received) = mpsc::channel();
        let waiter = std::thread::spawn(move || {
            started.send(()).unwrap();
            let result = wait_for_activity_until_with(
                Some(&listener),
                &owned_channel,
                Some(Instant::now() + Duration::from_secs(30)),
                &[original],
            );
            sent.send(result).unwrap();
        });
        ready.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(child.child.try_wait().unwrap().is_none());
        channel.wake();
        let outcome = received.recv_timeout(Duration::from_secs(2));
        if outcome.is_err() {
            child.finish(); // exact exit can release a broken wake-path test
        }
        waiter.join().unwrap();
        outcome
            .expect("local wake lost with extra holder/deadline")
            .unwrap();
        let mut wake = libc::pollfd {
            fd: channel.reader.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(
            unsafe { libc::poll(&mut wake, 1, 0) },
            0,
            "delivered local wake must still drain"
        );
        assert!(
            child.child.try_wait().unwrap().is_none(),
            "local wake must not wait for the original to exit"
        );
        child.finish();
    }

    fn proof() -> HostSessionProof {
        HostSessionProof {
            host_session_id: HostSessionId::new("session"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("incarnation"),
        }
    }

    fn paths(directory: PathBuf) -> RuntimePaths {
        RuntimePaths {
            socket: directory.join(SOCKET_FILE_NAME),
            lock: directory.join("cagentsd.lock"),
            directory,
        }
    }

    #[test]
    fn replacement_owner_times_out_while_its_listener_backlog_is_full() {
        use std::{sync::mpsc, time::Duration};

        let root = tempdir().unwrap();
        let paths = paths(root.path().to_owned());
        let mut proof = proof();
        proof.boot_id = read_boot_id().unwrap();
        let pid = std::process::id();
        fs::write(
            &paths.lock,
            serde_json::to_vec(&serde_json::json!({ "pid": pid, "proof": proof })).unwrap(),
        )
        .unwrap();
        let _lease = HostLease::acquire_for_maintenance(&paths).unwrap();
        let listener = crate::descriptor::bind(&paths.socket).unwrap();
        // SAFETY: the fixture exclusively owns the listening descriptor.
        assert_eq!(
            unsafe { libc::listen(listener.as_raw_fd(), crate::descriptor::ONE_PENDING_BACKLOG) },
            0
        );
        let _pending = std::os::unix::net::UnixStream::connect(&paths.socket).unwrap();

        let socket = paths.socket.clone();
        let expected = proof.clone();
        let (finished, result) = mpsc::channel();
        let dial = std::thread::spawn(move || {
            let _budget = crate::control::ordinary_budget::quick();
            let _ = finished.send(replacement_owner(&socket, &expected));
        });
        let result = result.recv_timeout(Duration::from_secs(3));
        if result.is_err() {
            // Release a regressed blocking dial before reporting the failure.
            drop(listener);
            dial.join().unwrap();
            panic!("replacement owner dial did not finish: {result:?}");
        }
        dial.join().unwrap();
        assert!(matches!(
            result.unwrap(),
            Err(PlatformError::Io(error)) if error.kind() == io::ErrorKind::TimedOut
        ));
        let _accepted = crate::descriptor::accept(&listener).unwrap();
        assert_eq!(replacement_owner(&paths.socket, &proof).unwrap(), pid);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn special_daemon_locks_are_rejected_before_blocking_open() {
        use std::os::unix::{ffi::OsStrExt, fs::FileTypeExt};
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        const CASE: &str = "CAGENTS_DAEMON_FIFO_CHECK";
        const TEST: &str = "daemon::tests::special_daemon_locks_are_rejected_before_blocking_open";
        if let Ok(case) = std::env::var(CASE) {
            let paths = RuntimePaths::discover().unwrap();
            assert!(
                fs::symlink_metadata(&paths.lock)
                    .unwrap()
                    .file_type()
                    .is_fifo()
            );
            eprintln!("owned daemon FIFO validation case={case}");
            let result = match case.as_str() {
                "held" => HostLease::is_held(&paths).map(|_| ()),
                "executable" => running_executable().map(|_| ()),
                "owner" => lease_owner(&paths.lock, &proof()).map(|_| ()),
                "terminate" => terminate_daemon_from_lock(Duration::from_secs(1)).map(|_| ()),
                #[cfg(feature = "host")]
                "acquire" => HostLease::acquire(&paths, &proof()).map(|_| ()),
                #[cfg(feature = "host")]
                "maintenance" => HostLease::acquire_for_maintenance(&paths).map(|_| ()),
                #[cfg(feature = "ui")]
                "recovery" => {
                    RecoveryLease::acquire(&paths.socket, Duration::from_millis(50)).map(|_| ())
                }
                _ => panic!("unknown daemon lock fixture case"),
            };
            let expected = if case == "recovery" {
                paths.lock.with_file_name("cagentsd.recovery.lock")
            } else {
                paths.lock
            };
            assert!(
                matches!(result, Err(PlatformError::UnsafeLockPath { path }) if path == expected)
            );
            return;
        }

        // XDG_RUNTIME_DIR is process-global. Each real API runs in an exact
        // subprocess, where a blocking regression is bounded and cleaned up
        // through its original pidfd rather than stranding a libtest thread.
        let runtime = tempdir().unwrap();
        let directory = runtime.path().join(instance::runtime_subdirectory());
        fs::create_dir(&directory).unwrap();
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
        for name in ["cagentsd.lock", "cagentsd.recovery.lock"] {
            let path = directory.join(name);
            let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        }
        for case in [
            "held",
            "executable",
            "owner",
            "terminate",
            #[cfg(feature = "host")]
            "acquire",
            #[cfg(feature = "host")]
            "maintenance",
            #[cfg(feature = "ui")]
            "recovery",
        ] {
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture", "--test-threads=1"])
                .env(CASE, case)
                .env("XDG_RUNTIME_DIR", runtime.path())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, child.id(), 0) };
            if raw < 0 {
                let error = io::Error::last_os_error();
                // Still the sole owner of this fresh, unreaped fixture child.
                let _ = child.kill();
                let _ = child.wait();
                panic!("cannot capture fixture process identity: {error}");
            }
            let identity = unsafe { File::from_raw_fd(raw as i32) };
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut timed_out = false;
            while child.try_wait().unwrap().is_none() {
                if Instant::now() >= deadline {
                    timed_out = true;
                    assert_eq!(
                        unsafe {
                            libc::syscall(
                                libc::SYS_pidfd_send_signal,
                                identity.as_raw_fd(),
                                libc::SIGKILL,
                                std::ptr::null::<libc::siginfo_t>(),
                                0,
                            )
                        },
                        0
                    );
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let output = child.wait_with_output().unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                stderr.contains(&format!("owned daemon FIFO validation case={case}")),
                "exact fixture must run: {stdout}; {stderr}"
            );
            assert!(
                !timed_out && output.status.success(),
                "{case}: {stdout}; {stderr}"
            );
            assert!(
                fs::symlink_metadata(directory.join("cagentsd.lock"))
                    .unwrap()
                    .file_type()
                    .is_fifo()
            );
            assert!(
                fs::symlink_metadata(directory.join("cagentsd.recovery.lock"))
                    .unwrap()
                    .file_type()
                    .is_fifo()
            );
        }
    }

    #[test]
    fn child_exec_seals_inherited_assets_without_closing_standard_output() {
        use std::os::unix::process::CommandExt;

        let asset = tempfile::tempfile().unwrap();
        let fd = asset.as_raw_fd();
        let mut child = std::process::Command::new("/bin/sh");
        child.args([
            "-c",
            "if [ -e \"/proc/self/fd/$1\" ]; then exit 42; fi; test -z \"${CAGENTS_UI_UPDATE_GUARD_FD+x}${CAGENTS_INSTALL_RESULT_FD+x}${CAGENTS_INSTALL_OWNER_CLI+x}${CAGENTS_ARCHIVE+x}${CAGENTS_CHECKSUMS+x}${CAGENTS_REPOSITORY+x}\" || exit 43; printf ready",
            "descriptor-probe",
            &fd.to_string(),
        ]);
        for name in [
            crate::instance::INSTALL_GUARD_ENV,
            "CAGENTS_INSTALL_RESULT_FD",
            "CAGENTS_INSTALL_OWNER_CLI",
            "CAGENTS_ARCHIVE",
            "CAGENTS_CHECKSUMS",
            "CAGENTS_REPOSITORY",
        ] {
            child.env(name, "installer-only");
        }
        crate::install_guard::sanitize_child_environment(&mut child);
        // SAFETY: this child-only hook calls async-signal-safe descriptor syscalls.
        // Clearing CLOEXEC models installer assets intentionally passed to a worker.
        unsafe {
            child.pre_exec(move || {
                if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                seal_inherited_descriptors()
            });
        }
        let output = child.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, b"ready");
    }

    #[cfg(feature = "host")]
    fn mode(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[cfg(feature = "host")]
    #[test]
    fn runtime_directory_symlink_fails_closed_without_touching_target() {
        let root = tempdir().unwrap();
        let target = root.path().join("target");
        fs::create_dir(&target).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
        let marker = target.join("marker");
        fs::write(&marker, b"untouched").unwrap();
        let directory = root.path().join("runtime");
        symlink(&target, &directory).unwrap();

        let result = HostLease::acquire(&paths(directory.clone()), &proof());

        assert!(matches!(
            result,
            Err(PlatformError::UnsafeRuntimeDirectory { path }) if path == directory
        ));
        assert_eq!(fs::read(&marker).unwrap(), b"untouched");
        assert_eq!(mode(&target), 0o755);
        assert!(!target.join("cagentsd.lock").exists());
    }

    #[cfg(feature = "host")]
    #[test]
    fn lock_symlink_fails_closed_without_touching_target() {
        let root = tempdir().unwrap();
        let directory = root.path().join("runtime");
        fs::create_dir(&directory).unwrap();
        let target = root.path().join("target");
        fs::write(&target, b"untouched").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
        symlink(&target, directory.join("cagentsd.lock")).unwrap();

        let result = HostLease::acquire(&paths(directory), &proof());

        assert!(result.is_err());
        assert_eq!(fs::read(&target).unwrap(), b"untouched");
        assert_eq!(mode(&target), 0o644);
    }

    fn hardlinked_lock_fixture() -> (tempfile::TempDir, RuntimePaths, PathBuf) {
        let root = tempdir().unwrap();
        let directory = root.path().join("runtime");
        fs::create_dir(&directory).unwrap();
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
        let target = root.path().join("owned-existing-file.txt");
        fs::write(&target, b"existing owned content must remain intact\n").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
        let paths = paths(directory);
        fs::hard_link(&target, &paths.lock).unwrap();
        assert_eq!(fs::metadata(&target).unwrap().nlink(), 2);
        assert_eq!(
            fs::metadata(&target).unwrap().ino(),
            fs::metadata(&paths.lock).unwrap().ino()
        );
        (root, paths, target)
    }

    #[cfg(feature = "host")]
    #[test]
    fn hardlinked_daemon_lock_is_refused_before_rewriting_the_other_name() {
        let (_root, paths, target) = hardlinked_lock_fixture();
        let before = fs::metadata(&target).unwrap();
        let contents = fs::read(&target).unwrap();

        assert!(matches!(
            HostLease::acquire(&paths, &proof()),
            Err(PlatformError::UnsafeLockLinkCount { path, links: 2 }) if path == paths.lock
        ));

        let after = fs::metadata(&target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), contents);
        assert_eq!((after.dev(), after.ino()), (before.dev(), before.ino()));
        assert_eq!(after.mode() & 0o777, 0o640);
        assert_eq!(after.nlink(), 2);
    }

    #[test]
    fn hardlinked_lock_read_paths_refuse_without_recovering_the_socket() {
        let (_root, paths, target) = hardlinked_lock_fixture();
        let before = fs::metadata(&target).unwrap();
        let contents = fs::read(&target).unwrap();
        leave_stale_socket(&paths.socket);

        assert!(matches!(
            HostLease::is_held(&paths),
            Err(PlatformError::UnsafeLockLinkCount { path, links: 2 }) if path == paths.lock
        ));
        assert!(matches!(
            lease_owner(&paths.lock, &proof()),
            Err(PlatformError::UnsafeLockLinkCount { path, links: 2 }) if path == paths.lock
        ));
        let mut lock = File::open(&paths.lock).unwrap();
        assert!(matches!(
            daemon_pidfd_from_lock(&mut lock, &paths),
            Err(PlatformError::UnsafeLockLinkCount { path, links: 2 }) if path == paths.lock
        ));

        assert!(paths.socket.exists());
        let after = fs::metadata(&target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), contents);
        assert_eq!((after.dev(), after.ino()), (before.dev(), before.ino()));
        assert_eq!(after.mode() & 0o777, 0o640);
        assert_eq!(after.nlink(), 2);
    }

    #[cfg(feature = "host")]
    #[test]
    fn new_runtime_and_lock_paths_are_private() {
        let root = tempdir().unwrap();
        let paths = paths(root.path().join("runtime"));

        let lease = HostLease::acquire(&paths, &proof()).unwrap();

        assert_eq!(mode(&paths.directory), PRIVATE_DIRECTORY_MODE);
        assert_eq!(mode(&paths.lock), PRIVATE_FILE_MODE);
        assert!(fs::symlink_metadata(&paths.lock).unwrap().is_file());
        drop(lease);
    }

    #[cfg(feature = "host")]
    #[test]
    fn shutdown_remains_running_after_the_listening_socket_closes() {
        let root = tempdir().unwrap();
        let paths = paths(root.path().join("runtime"));
        let lease = HostLease::acquire(&paths, &proof()).unwrap();
        let listener = crate::descriptor::bind(&paths.socket).unwrap();
        drop(listener);
        fs::remove_file(&paths.socket).unwrap();

        assert!(HostLease::is_held(&paths).unwrap());
        drop(lease);
        assert!(!HostLease::is_held(&paths).unwrap());
    }

    #[cfg(feature = "host")]
    #[test]
    fn existing_runtime_and_lock_paths_are_made_private() {
        let root = tempdir().unwrap();
        let directory = root.path().join("runtime");
        fs::create_dir(&directory).unwrap();
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o755)).unwrap();
        let paths = paths(directory);
        fs::write(&paths.lock, b"stale metadata").unwrap();
        fs::set_permissions(&paths.lock, fs::Permissions::from_mode(0o644)).unwrap();

        let lease = HostLease::acquire(&paths, &proof()).unwrap();

        assert_eq!(mode(&paths.directory), PRIVATE_DIRECTORY_MODE);
        assert_eq!(mode(&paths.lock), PRIVATE_FILE_MODE);
        drop(lease);
    }

    #[test]
    fn validated_pidfd_pins_the_process_that_owns_the_lock() {
        let root = tempdir().unwrap();
        let lock = File::create(root.path().join("lock")).unwrap();

        let process = open_validated_pidfd(&lock, std::process::id()).unwrap();
        assert_eq!(process.pid(), std::process::id());
        assert!(!process.exited().unwrap());

        // A file this process no longer holds open proves nothing.
        let unheld = File::create(root.path().join("other"))
            .unwrap()
            .metadata()
            .unwrap();
        let error =
            open_validated_pidfd(&File::open(root.path().join("other")).unwrap(), 1).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(!process.holds_open(&unheld).unwrap());
    }

    fn leave_stale_socket(path: &Path) {
        let listener = crate::descriptor::bind(path).unwrap();
        shut_down_test_listener(listener);
    }

    #[test]
    fn dead_daemon_lock_recovers_its_stale_socket() {
        #[cfg(target_os = "macos")]
        if !isolated_handoff_coordinator() {
            return;
        }
        let root = tempdir().unwrap();
        let paths = paths(root.path().to_path_buf());
        leave_stale_socket(&paths.socket);
        let lock = File::create(&paths.lock).unwrap();

        let pidfd = open_daemon_pidfd_or_recover(&lock, &paths, u32::MAX).unwrap();

        assert!(pidfd.is_none());
        assert!(!paths.socket.exists());
    }

    #[test]
    fn unheld_corrupt_lock_recovers_without_parsing_metadata() {
        #[cfg(target_os = "macos")]
        if !isolated_handoff_coordinator() {
            return;
        }
        let root = tempdir().unwrap();
        let paths = paths(root.path().to_path_buf());
        leave_stale_socket(&paths.socket);
        fs::write(&paths.lock, b"truncated").unwrap();
        fs::set_permissions(&paths.lock, fs::Permissions::from_mode(PRIVATE_FILE_MODE)).unwrap();
        let mut lock = File::open(&paths.lock).unwrap();

        let pidfd = daemon_pidfd_from_lock(&mut lock, &paths).unwrap();

        assert!(pidfd.is_none());
        assert!(!paths.socket.exists());
    }

    #[cfg(feature = "host")]
    #[test]
    fn non_directory_runtime_path_and_mismatched_owners_are_rejected() {
        let root = tempdir().unwrap();
        let not_directory = root.path().join("runtime");
        fs::write(&not_directory, b"untouched").unwrap();
        let metadata = fs::symlink_metadata(&not_directory).unwrap();

        assert!(matches!(
            validate_runtime_directory(&not_directory, &metadata, current_uid()),
            Err(PlatformError::UnsafeRuntimeDirectory { .. })
        ));

        let directory = root.path().join("directory");
        fs::create_dir(&directory).unwrap();
        let directory_metadata = fs::symlink_metadata(&directory).unwrap();
        let wrong_uid = current_uid().wrapping_add(1);
        assert!(matches!(
            validate_runtime_directory(&directory, &directory_metadata, wrong_uid),
            Err(PlatformError::WrongRuntimeOwner { .. })
        ));

        assert!(matches!(
            validate_lock_file(&directory, &directory_metadata, current_uid()),
            Err(PlatformError::UnsafeLockPath { .. })
        ));

        let lock = root.path().join("lock");
        fs::write(&lock, b"untouched").unwrap();
        let lock_metadata = fs::symlink_metadata(&lock).unwrap();
        assert!(matches!(
            validate_lock_file(&lock, &lock_metadata, wrong_uid),
            Err(PlatformError::WrongRuntimeOwner { .. })
        ));
        assert_eq!(fs::read(&not_directory).unwrap(), b"untouched");
        assert_eq!(fs::read(&lock).unwrap(), b"untouched");
    }

    /// A private kernel lease/listener fixture, not a provider or a substitute
    /// daemon protocol. All children remain direct children of this test.
    struct StopFixture {
        child: std::process::Child,
        input: Option<std::process::ChildStdin>,
        output: Option<std::process::ChildStdout>,
    }

    impl StopFixture {
        fn start(paths: &RuntimePaths, mode: &str) -> Self {
            use std::process::{Command, Stdio};
            let script = r#"import fcntl,json,os,signal,socket,sys
mode=sys.argv[3]
def say(line):
    os.write(1, (line+'\n').encode())
terminate={signal.SIGTERM}
assert signal.getsignal(signal.SIGTERM)==signal.SIG_IGN
# Deliver a stop synchronously. A Python handler can become pending just
# before a blocking stdin read, stranding the fixture until stdin changes.
signal.pthread_sigmask(signal.SIG_BLOCK, terminate)
# An inherited ignored disposition can discard a blocked signal on macOS.
signal.signal(signal.SIGTERM, signal.SIG_DFL)
f=open(sys.argv[1], 'a+')
os.chmod(sys.argv[1], 0o600)
fcntl.flock(f, fcntl.LOCK_EX)
f.seek(0);f.truncate()
json.dump({'pid':os.getpid(), 'proof':json.loads(sys.argv[4])}, f);f.flush()
listener=socket.socket(socket.AF_UNIX)
listener.bind(sys.argv[2]);listener.listen(4)
def release():
    listener.close()
    if mode!='leftover':
        os.unlink(sys.argv[2])
    f.close()
say('ready')
signals=0
if mode!='replacement':
    assert signal.sigwait(terminate)==signal.SIGTERM
    signals=1
    say('stopping')
    if mode in ('normal','leftover'):
        release()
        sys.exit(0)
for line in sys.stdin:
    if line.strip()=='release':
        release()
        if mode=='transfer':
            say('released')
        else:
            sys.exit(0)
    elif line.strip()=='park':
        listener.close();os.unlink(sys.argv[2])
        say('parked')
    elif line.strip()=='signals':
        say('signals:'+str(signals+int(signal.SIGTERM in signal.sigpending())))
    elif line.strip()=='exit':
        sys.exit(0)
"#;
            // Keep the fixture a direct child while exercising the SIG_IGN
            // disposition that can survive exec from its launcher.
            let launcher = r#"import os,signal,sys
signal.signal(signal.SIGTERM, signal.SIG_IGN)
os.execv(sys.executable, [sys.executable, '-I', '-B', '-c', *sys.argv[1:]])
"#;
            let child = Command::new("/usr/bin/python3")
                .args(["-I", "-B", "-c", launcher, script])
                .arg(&paths.lock)
                .arg(&paths.socket)
                .arg(mode)
                .arg(serde_json::to_string(&proof()).unwrap())
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            // Establish cleanup before any fallible pipe/identity observation.
            let mut fixture = Self {
                child,
                input: None,
                output: None,
            };
            fixture.input = fixture.child.stdin.take();
            fixture.output = fixture.child.stdout.take();
            assert_eq!(fixture.line(), "ready");
            fixture
        }

        fn line(&mut self) -> String {
            use std::io::Read;
            use std::time::{Duration, Instant};
            let deadline = Instant::now() + Duration::from_secs(10);
            let output = self.output.as_mut().unwrap();
            let mut bytes = Vec::new();
            loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(
                    !remaining.is_zero(),
                    "private stop fixture did not publish its event"
                );
                let mut event = libc::pollfd {
                    fd: output.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: one live pipe descriptor and writable event structure.
                let result = unsafe {
                    libc::poll(
                        &mut event,
                        1,
                        remaining.as_millis().min(i32::MAX as u128) as i32,
                    )
                };
                if result < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                assert!(result > 0, "private stop fixture event timed out");
                let mut byte = [0];
                assert_eq!(
                    output.read(&mut byte).unwrap(),
                    1,
                    "private stop fixture exited before its event"
                );
                if byte[0] == b'\n' {
                    return String::from_utf8(bytes).unwrap();
                }
                bytes.push(byte[0]);
                assert!(bytes.len() <= 4096);
            }
        }

        fn send(&mut self, command: &[u8]) {
            use std::io::Write;
            self.input.as_mut().unwrap().write_all(command).unwrap();
        }
    }

    impl Drop for StopFixture {
        fn drop(&mut self) {
            // These are exclusively owned, unreaped direct fixture children;
            // no provider, descendant, numeric-PID discovery or production state.
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    #[test]
    fn rebuild_stop_waits_for_original_exit_and_preserves_live_timeout() {
        use std::time::Duration;
        // The successful stops return as soon as the pinned process exits.
        // Only the retained case must wait out its full timeout.
        let patient = Duration::from_secs(60);
        let root = tempdir().unwrap();
        let paths = paths(root.path().to_path_buf());
        let mut normal = StopFixture::start(&paths, "normal");
        let pin =
            open_validated_pidfd(&File::open(&paths.lock).unwrap(), normal.child.id()).unwrap();
        assert!(terminate_daemon_at(&paths, patient).unwrap());
        assert!(
            pin.wait_for_exit(Duration::ZERO).unwrap(),
            "success requires the ORIGINAL process exit, not just SIGTERM delivery"
        );
        let status = normal.child.wait().unwrap();
        assert!(status.success(), "normal fixture exited with {status}");
        assert!(!HostLease::is_held(&paths).unwrap());
        assert!(!paths.socket.exists());

        let mut retained = StopFixture::start(&paths, "hold");
        let original_contents = fs::read(&paths.lock).unwrap();
        let socket = fs::symlink_metadata(&paths.socket).unwrap();
        let selected = paths.clone();
        let stopping =
            std::thread::spawn(move || terminate_daemon_at(&selected, Duration::from_secs(2)));
        // Observe actual signal delivery before awaiting the bounded refusal.
        // The child cannot exit until this test explicitly releases its gate.
        assert_eq!(retained.line(), "stopping");
        let error = stopping.join().unwrap().unwrap_err();
        assert!(
            matches!(error, PlatformError::Io(ref error) if error.kind() == io::ErrorKind::TimedOut),
            "{error}"
        );
        assert!(
            error
                .to_string()
                .contains(&format!("(process {})", retained.child.id())),
            "the timeout names the process to wait for: {error}"
        );
        assert!(retained.child.try_wait().unwrap().is_none());
        assert!(HostLease::is_held(&paths).unwrap());
        assert_eq!(fs::read(&paths.lock).unwrap(), original_contents);
        let after = fs::symlink_metadata(&paths.socket).unwrap();
        assert_eq!(
            (after.dev(), after.ino()),
            (socket.dev(), socket.ino()),
            "timeout must not remove the original live endpoint"
        );
        retained.send(b"release\n");
        let status = retained.child.wait().unwrap();
        assert!(status.success(), "retained fixture exited with {status}");
        assert!(!HostLease::is_held(&paths).unwrap());
        assert!(!paths.socket.exists());

        // An owner that exits without removing its listener leaves a stale
        // socket behind; once its lease is free, nothing can be serving it.
        let mut leftover = StopFixture::start(&paths, "leftover");
        assert!(terminate_daemon_at(&paths, patient).unwrap());
        let status = leftover.child.wait().unwrap();
        assert!(status.success(), "leftover fixture exited with {status}");
        assert!(!HostLease::is_held(&paths).unwrap());
        assert!(
            !paths.socket.exists(),
            "the exited owner's stale listener is removed"
        );
    }

    #[test]
    fn rebuild_stop_recovers_unheld_corrupt_metadata_but_not_a_replaced_lock() {
        #[cfg(target_os = "macos")]
        if !isolated_handoff_coordinator() {
            return;
        }
        use std::time::Duration;
        let root = tempdir().unwrap();
        let paths = paths(root.path().to_path_buf());
        fs::write(&paths.lock, b"truncated").unwrap();
        leave_stale_socket(&paths.socket);
        assert!(!terminate_daemon_at(&paths, Duration::from_secs(5)).unwrap());
        assert_eq!(fs::read(&paths.lock).unwrap(), b"truncated");
        assert!(!paths.socket.exists());

        // The exited owner's lease no longer names the lock path: a stale
        // listener there belongs to whatever lock replaced it, not to us.
        let original = File::open(&paths.lock).unwrap();
        fs::rename(&paths.lock, root.path().join("original.lock")).unwrap();
        fs::write(&paths.lock, b"replacement").unwrap();
        fs::set_permissions(&paths.lock, fs::Permissions::from_mode(0o600)).unwrap();
        leave_stale_socket(&paths.socket);
        let endpoint = fs::symlink_metadata(&paths.socket).unwrap();
        remove_exited_owner_socket(&original, &paths).unwrap();
        let after = fs::symlink_metadata(&paths.socket).unwrap();
        assert_eq!((after.dev(), after.ino()), (endpoint.dev(), endpoint.ino()));
        assert!(!HostLease::is_lock_held(&root.path().join("original.lock")).unwrap());

        // With the same lock still named, the stale listener is removed.
        let named = File::open(&paths.lock).unwrap();
        remove_exited_owner_socket(&named, &paths).unwrap();
        assert!(!paths.socket.exists());
        assert!(!HostLease::is_held(&paths).unwrap());
    }

    #[test]
    fn rebuild_stop_never_signals_or_unlinks_a_replacement_owner() {
        use std::time::Duration;
        for different_inode in [false, true] {
            let root = tempdir().unwrap();
            let paths = paths(root.path().to_path_buf());
            let mut original = StopFixture::start(&paths, "transfer");
            let selected = paths.clone();
            let stopping =
                std::thread::spawn(move || terminate_daemon_at(&selected, Duration::from_secs(5)));
            assert_eq!(original.line(), "stopping");
            if different_inode {
                // The original keeps its kernel lease while a distinct inode
                // and listener become current at the same named paths.
                fs::rename(&paths.lock, root.path().join("original.lock")).unwrap();
                original.send(b"park\n");
                assert_eq!(original.line(), "parked");
                assert!(HostLease::is_lock_held(&root.path().join("original.lock")).unwrap());
            } else {
                // Real HostLease::drop ordering permits a successor after the
                // socket/lease release but before original process exit.
                original.send(b"release\n");
                assert_eq!(original.line(), "released");
            }
            let mut replacement = StopFixture::start(&paths, "replacement");
            let replacement_contents = fs::read(&paths.lock).unwrap();
            let replacement_socket = fs::symlink_metadata(&paths.socket).unwrap();
            original.send(b"exit\n");
            assert!(original.child.wait().unwrap().success());
            // The original stopped; the successor is not this stop's to end.
            assert!(stopping.join().unwrap().unwrap());
            replacement.send(b"signals\n");
            assert_eq!(replacement.line(), "signals:0");
            assert!(replacement.child.try_wait().unwrap().is_none());
            assert!(HostLease::is_held(&paths).unwrap());
            assert_eq!(fs::read(&paths.lock).unwrap(), replacement_contents);
            let socket = fs::symlink_metadata(&paths.socket).unwrap();
            assert_eq!(
                (socket.dev(), socket.ino()),
                (replacement_socket.dev(), replacement_socket.ino())
            );
            assert!(
                std::os::unix::net::UnixStream::connect(&paths.socket).is_ok(),
                "replacement listener must remain usable"
            );
            replacement.send(b"release\n");
            assert!(replacement.child.wait().unwrap().success());
        }
    }

    #[cfg(feature = "ui")]
    #[test]
    fn confirmed_restart_refuses_changed_proof_and_terminates_only_its_pinned_process() {
        use std::{
            io::BufRead,
            process::{Command, Stdio},
            time::Duration,
        };
        struct Child(std::process::Child);
        impl Drop for Child {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let root = tempdir().unwrap();
        let paths = paths(root.path().to_path_buf());
        let mut original = proof();
        original.boot_id = read_boot_id().unwrap();
        let script = r#"import fcntl,json,os,signal,sys,time
f=open(sys.argv[1], 'w+')
os.chmod(sys.argv[1], 0o600)
fcntl.flock(f, fcntl.LOCK_EX)
signal.signal(signal.SIGTERM, signal.SIG_IGN)
json.dump({'pid':os.getpid(), 'proof':json.loads(sys.argv[2])}, f)
f.flush()
print('ready', flush=True)
while True: time.sleep(1)
"#;
        let mut child = Child(
            Command::new("python3")
                .args(["-c", script])
                .arg(&paths.lock)
                .arg(serde_json::to_string(&original).unwrap())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut ready = String::new();
        std::io::BufReader::new(child.0.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        assert_eq!(ready.trim(), "ready");
        let target = restart_target_at(&paths).unwrap();
        let mut replacement = original.clone();
        replacement.host_incarnation = crate::model::HostIncarnation::new("different-incarnation");
        fs::write(
            &paths.lock,
            serde_json::to_vec(&serde_json::json!({ "pid": child.0.id(), "proof": replacement }))
                .unwrap(),
        )
        .unwrap();
        assert!(
            target
                .terminate_at(&paths, Duration::from_millis(20))
                .is_err()
        );
        assert!(
            child.0.try_wait().unwrap().is_none(),
            "obsolete consent cannot signal a changed owner"
        );
        fs::write(
            &paths.lock,
            serde_json::to_vec(&serde_json::json!({ "pid": child.0.id(), "proof": original }))
                .unwrap(),
        )
        .unwrap();
        target
            .terminate_at(&paths, Duration::from_millis(20))
            .unwrap();
        assert!(
            !child.0.wait().unwrap().success(),
            "the exact process that ignored graceful stop was terminated"
        );
    }

    #[cfg(feature = "ui")]
    #[test]
    fn recovery_lease_serializes_separate_openers_until_owner_drops() {
        let root = tempdir().unwrap();
        let socket = root.path().join(SOCKET_FILE_NAME);
        let lease = RecoveryLease::acquire(&socket, std::time::Duration::ZERO).unwrap();
        assert!(matches!(
            RecoveryLease::acquire(&socket, std::time::Duration::from_millis(5)),
            Err(PlatformError::Io(error)) if error.kind() == io::ErrorKind::TimedOut
        ));
        drop(lease);
        let replacement = RecoveryLease::acquire(&socket, std::time::Duration::ZERO).unwrap();
        // Releasing an earlier owner must not unlink the shared lock identity.
        assert!(matches!(
            RecoveryLease::acquire(&socket, std::time::Duration::ZERO),
            Err(PlatformError::Io(error)) if error.kind() == io::ErrorKind::TimedOut
        ));
        drop(replacement);
    }

    #[cfg(feature = "ui")]
    #[test]
    fn recovery_lease_rejects_symlink_without_touching_target() {
        let root = tempdir().unwrap();
        let target = root.path().join("target");
        fs::write(&target, b"untouched").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&target, root.path().join("cagentsd.recovery.lock")).unwrap();
        assert!(
            RecoveryLease::acquire(
                &root.path().join(SOCKET_FILE_NAME),
                std::time::Duration::ZERO,
            )
            .is_err()
        );
        assert_eq!(fs::read(&target).unwrap(), b"untouched");
    }

    #[cfg(feature = "host")]
    #[test]
    fn store_maintenance_preserves_handoff_and_excludes_adoption() {
        if !isolated_handoff_coordinator() {
            return;
        }
        let root = tempdir().unwrap();
        let paths = paths(root.path().join("runtime"));
        let mut ended = std::process::Command::new("true").spawn().unwrap();
        let ended_pid = ended.id();
        ended.wait().unwrap();
        let mut original = HostLease::acquire(&paths, &proof()).unwrap();
        let reservation = original.lock.try_clone().unwrap();
        original.shared_handoff = true;
        drop(original);
        fs::write(&paths.lock, format!("{{\"pid\":{ended_pid}}}")).unwrap();
        let metadata = fs::read(&paths.lock).unwrap();

        let maintenance = HostLease::acquire_for_store_maintenance(
            &paths,
            Some(reservation.try_clone().unwrap()),
        )
        .unwrap();
        assert!(matches!(
            HostLease::acquire_with_handoff(
                &paths,
                &proof(),
                Some(reservation.try_clone().unwrap())
            ),
            Err(PlatformError::AlreadyRunning { .. })
        ));
        drop(maintenance);
        assert!(HostLease::is_held(&paths).unwrap());
        assert_eq!(fs::read(&paths.lock).unwrap(), metadata);

        // Publication precedes the listener: a live successor must refuse
        // maintenance even when it shares the worker's inventory description.
        let successor = HostLease::acquire_with_handoff(
            &paths,
            &proof(),
            Some(reservation.try_clone().unwrap()),
        )
        .unwrap();
        assert!(!paths.socket.exists());
        assert!(matches!(
            HostLease::acquire_for_store_maintenance(
                &paths,
                Some(reservation.try_clone().unwrap())
            ),
            Err(PlatformError::AlreadyRunning { .. })
        ));
        drop(successor);
        assert!(HostLease::is_held(&paths).unwrap());
        fs::write(&paths.lock, b"unreadable").unwrap();
        assert!(
            HostLease::acquire_for_store_maintenance(
                &paths,
                Some(reservation.try_clone().unwrap())
            )
            .is_err()
        );
        assert!(HostLease::is_held(&paths).unwrap());
        drop(reservation);
        assert!(!HostLease::is_held(&paths).unwrap());
    }

    #[cfg(feature = "host")]
    #[test]
    fn handoff_rejects_mismatched_inode_and_unheld_descriptors() {
        let root = tempdir().unwrap();
        let expected = paths(root.path().join("expected"));
        let original = HostLease::acquire(&expected, &proof()).unwrap();
        drop(original);
        let unrelated = paths(root.path().join("unrelated"));
        let unrelated_lease = HostLease::acquire(&unrelated, &proof()).unwrap();
        let error = HostLease::acquire_with_handoff(
            &expected,
            &proof(),
            Some(unrelated_lease.lock.try_clone().unwrap()),
        )
        .err()
        .expect("a held lease for another inode cannot be adopted");
        assert!(
            error.to_string().contains("different lease inode"),
            "{error}"
        );
        let unheld = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&expected.lock)
            .unwrap();
        let error = HostLease::acquire_with_handoff(&expected, &proof(), Some(unheld))
            .err()
            .expect("an unlocked descriptor is not a handoff");
        #[cfg(target_os = "linux")]
        let reason = "unheld lease";
        #[cfg(target_os = "macos")]
        let reason = "inherited description has never held a flock";
        assert!(error.to_string().contains(reason), "{error}");
        assert!(HostLease::is_held(&unrelated).unwrap());
        assert!(!HostLease::is_held(&expected).unwrap());
    }

    #[cfg(feature = "host")]
    #[test]
    fn blocking_handoff_excludes_companion_autostart_until_worker_releases() {
        use std::sync::mpsc;
        use std::time::Duration;

        if !isolated_handoff_coordinator() {
            return;
        }
        let root = tempdir().unwrap();
        let paths = paths(root.path().join("runtime"));
        let original = HostLease::acquire(&paths, &proof()).unwrap();
        let waiting_paths = paths.clone();
        let (sender, receiver) = mpsc::sync_channel(1);
        let waiter = std::thread::spawn(move || {
            sender
                .send(lease_handoff::LeaseHandoff::wait(
                    &waiting_paths,
                    std::process::id(),
                ))
                .unwrap();
        });
        assert!(matches!(
            receiver.recv_timeout(Duration::from_millis(30)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        assert!(matches!(
            HostLease::acquire(&paths, &proof()),
            Err(PlatformError::AlreadyRunning { .. })
        ));
        drop(original);
        let handoff = receiver
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        waiter.join().unwrap();
        // Model an older companion's nonblocking autostart during the interval
        // after checkpointing and before the successor process is launched.
        assert!(matches!(
            HostLease::acquire(&paths, &proof()),
            Err(PlatformError::AlreadyRunning { .. })
        ));
        drop(handoff);
        let _manual_restart = HostLease::acquire(&paths, &proof()).unwrap();
    }

    #[cfg(feature = "host")]
    #[test]
    fn handoff_survives_cli_forwarding_and_successor_exit_without_leaking_to_children() {
        use std::io::BufRead;
        use std::os::unix::process::CommandExt;
        use std::process::{Child, Command, Stdio};
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        const TEST: &str = "daemon::tests::handoff_survives_cli_forwarding_and_successor_exit_without_leaking_to_children";
        const MODE: &str = "CAGENTS_TEST_LEASE_HANDOFF_MODE";
        const EXIT: &str = "CAGENTS_TEST_LEASE_HANDOFF_EXIT";
        if let Ok(mode) = env::var(MODE) {
            assert!(lease_handoff::has_inherited_lease().unwrap());
            if mode == "cli" {
                let mut command = Command::new(env::current_exe().unwrap());
                command
                    .args(["--exact", TEST, "--nocapture", "--test-threads=1"])
                    .env(MODE, "daemon")
                    .stdin(Stdio::inherit());
                crate::install_guard::sanitize_child_environment(&mut command);
                // Follow the real CLI spawn order: seal everything, then
                // explicitly restore only the daemon's inherited authority.
                unsafe { command.pre_exec(seal_inherited_descriptors) };
                lease_handoff::inherit_daemon_lease(&mut command).unwrap();
                let status = command.status().unwrap();
                std::process::exit(status.code().unwrap_or(99));
            }
            assert_eq!(mode, "daemon");
            // Only this exact test runs in the fixture. No concurrent test or
            // other fixture thread reads the environment while it is consumed.
            let inherited = unsafe { lease_handoff::take_inherited_lease() }
                .unwrap()
                .unwrap();
            assert!(env::var_os(lease_handoff::DAEMON_LEASE_ENV).is_none());
            assert!(!lease_handoff::has_inherited_lease().unwrap());
            assert_ne!(
                unsafe { libc::fcntl(inherited.as_raw_fd(), libc::F_GETFD) } & libc::FD_CLOEXEC,
                0
            );
            let paths = RuntimePaths::discover().unwrap();
            let successor =
                HostLease::acquire_with_handoff(&paths, &proof(), Some(inherited)).unwrap();
            let metadata: StoredLockMetadata =
                serde_json::from_slice(&fs::read(&paths.lock).unwrap()).unwrap();
            assert_eq!(metadata.pid, std::process::id());
            let mut provider = Command::new("/bin/sh");
            provider
                .args([
                    "-c",
                    "test -z \"${CAGENTS_DAEMON_LEASE_FD+x}\" && test ! -e /proc/self/fd/199 && test ! -e \"/proc/self/fd/$1\"",
                    "ordinary-child",
                    &successor.lock.as_raw_fd().to_string(),
                ])
                .env(lease_handoff::DAEMON_LEASE_ENV, "199");
            crate::install_guard::sanitize_child_environment(&mut provider);
            unsafe { provider.pre_exec(seal_inherited_descriptors) };
            assert!(provider.status().unwrap().success());
            println!("lease-adopted-and-child-sealed");
            io::stdout().flush().unwrap();
            io::stdin().read_exact(&mut [0_u8]).unwrap();
            let exit = env::var(EXIT).unwrap().parse().unwrap();
            if exit != 0 {
                drop(successor);
            }
            // On the serving-success path skip destructors, as a daemon crash
            // would: the kernel must release its last copy of the descriptor.
            std::process::exit(exit);
        }
        if !isolated_handoff_coordinator() {
            return;
        }

        struct FixtureChild(Child);
        impl Drop for FixtureChild {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        for exit in [0, 17] {
            let runtime = tempdir().unwrap();
            let paths = paths(runtime.path().join(instance::runtime_subdirectory()));
            let original = HostLease::acquire(&paths, &proof()).unwrap();
            drop(original);
            let mut handoff =
                Some(lease_handoff::LeaseHandoff::wait(&paths, std::process::id()).unwrap());
            let mut command = Command::new(env::current_exe().unwrap());
            command
                .args(["--exact", TEST, "--nocapture", "--test-threads=1"])
                .env(MODE, "cli")
                .env(EXIT, exit.to_string())
                .env("XDG_RUNTIME_DIR", runtime.path())
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit());
            unsafe { command.pre_exec(seal_inherited_descriptors) };
            handoff.as_ref().unwrap().inherit(&mut command).unwrap();
            let mut child = FixtureChild(command.spawn().unwrap());
            // A Command retains its forwarding hook and therefore a duplicate
            // of the lease; release it before testing the worker guard's lifetime.
            drop(command);
            let stdout = child.0.stdout.take().unwrap();
            let (sender, receiver) = mpsc::sync_channel(1);
            let output = std::thread::spawn(move || {
                for line in io::BufReader::new(stdout).lines() {
                    if line.unwrap().contains("lease-adopted-and-child-sealed") {
                        sender.send(()).unwrap();
                        break;
                    }
                }
            });
            receiver
                .recv_timeout(Duration::from_secs(10))
                .expect("forwarded daemon never adopted the lease");
            output.join().unwrap();
            assert!(matches!(
                HostLease::acquire(&paths, &proof()),
                Err(PlatformError::AlreadyRunning { .. })
            ));
            if exit == 0 {
                // The serving successor owns the lease independently once the
                // worker closes its copy, before any client-window reopening.
                drop(handoff.take());
                assert!(HostLease::is_held(&paths).unwrap());
            }
            child.0.stdin.take().unwrap().write_all(b"x").unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            let status = loop {
                if let Some(status) = child.0.try_wait().unwrap() {
                    break status;
                }
                assert!(Instant::now() < deadline, "forwarded daemon did not exit");
                std::thread::sleep(Duration::from_millis(10));
            };
            assert_eq!(status.code(), Some(exit));
            if exit == 17 {
                // A failed startup retains the worker's recovery reservation
                // until the failure is durably recorded and recovery can start.
                assert!(matches!(
                    HostLease::acquire(&paths, &proof()),
                    Err(PlatformError::AlreadyRunning { .. })
                ));
            } else {
                // A crash after readiness must permit another start even
                // while the updater is still alive reopening its clients.
                assert!(!HostLease::is_held(&paths).unwrap());
            }
            drop(handoff);
            let _manual_restart = HostLease::acquire(&paths, &proof()).unwrap();
        }
    }
}
