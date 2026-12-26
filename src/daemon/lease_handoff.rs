//! Transfer one flock open-file description from the updater to its successor.
use super::*;
use std::{
    os::fd::BorrowedFd,
    os::unix::process::CommandExt,
    process::Command,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

pub(crate) const DAEMON_LEASE_ENV: &str = "CAGENTS_DAEMON_LEASE_FD";
pub(super) const DAEMON_LEASE_FD: i32 = 199;
const INSTALLER_LEASE_FD: i32 = 3;

// Validate once at CLI/daemon startup and immediately seal the reserved slot.
// Only explicit forwarding reopens it across exec; ordinary children never
// inherit the inventory reservation, even without a descriptor-sealing hook.
static INHERITED_LEASE: OnceLock<io::Result<Mutex<Option<File>>>> = OnceLock::new();

/// Unlike HostLease, this guard never unlinks a socket or explicitly unlocks:
/// the successor shares its open-file description and must retain the lock.
pub struct LeaseHandoff {
    lock: File,
}

/// Read the last owner without disturbing the cursor shared with the standby.
#[cfg(any(target_os = "macos", feature = "host"))]
pub(crate) fn recorded_owner(lock: &File) -> io::Result<(HostSessionProof, u32)> {
    decode_owner(&read_owner_bytes(lock)?)
}

/// Pin the live owner without connecting to its listener or removing a stale one.
#[cfg(target_os = "macos")]
pub(crate) fn observe_owner(
    paths: &RuntimePaths,
) -> Result<crate::pinned_process::PinnedProcess, PlatformError> {
    #[derive(serde::Deserialize)]
    struct Owner {
        proof: HostSessionProof,
        pid: u32,
    }
    let mut lock = open_lock(paths)?;
    let Owner {
        proof,
        pid: expected,
    } = read_lock_metadata_while_held(&mut lock)?;
    let (owner, process) = crate::daemon::lease_owner_process(&paths.lock, &proof)?;
    if owner != expected {
        return Err(io::Error::other("daemon lease owner changed").into());
    }
    Ok(process)
}

#[cfg(any(target_os = "macos", feature = "host"))]
pub(crate) fn decode_owner(bytes: &[u8]) -> io::Result<(HostSessionProof, u32)> {
    #[derive(serde::Deserialize)]
    struct Owner {
        proof: HostSessionProof,
        pid: u32,
    }
    let owner: Owner = parse_lock_metadata(bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    Ok((owner.proof, owner.pid))
}

#[cfg(any(target_os = "macos", feature = "host", feature = "test-support"))]
pub(crate) fn read_owner_bytes(lock: &File) -> io::Result<Vec<u8>> {
    use std::os::unix::fs::FileExt;

    const LIMIT: u64 = 16 * 1024;
    let len = lock.metadata()?.len();
    if len > LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Runtime owner record is too large",
        ));
    }
    let mut bytes = vec![0; len as usize];
    lock.read_exact_at(&mut bytes, 0)?;
    Ok(bytes)
}

pub(crate) struct HandoffSource {
    pub(crate) pid: u32,
    pub(crate) proof: HostSessionProof,
    process: PinnedProcess,
    // An adopted flock retains the original updater PID, which can differ
    // from the serving daemon pinned above. Compare like identities.
    pub(crate) locker_pid: Option<i32>,
}

impl HandoffSource {
    pub(crate) fn pin(
        paths: &RuntimePaths,
        proof: &HostSessionProof,
    ) -> Result<Self, PlatformError> {
        let lock = open_lock(paths)?;
        let pid = lease_owner(&paths.lock, proof)?;
        let process = open_validated_pidfd(&lock, pid)?;
        let locker_pid = holder_pid(paths)?;
        Ok(Self {
            pid,
            proof: proof.clone(),
            process,
            locker_pid,
        })
    }

    pub(crate) fn exited(&self) -> io::Result<bool> {
        self.exited_within(std::time::Duration::ZERO)
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn identity(&self) -> holder_registry::Process {
        holder_registry::Process {
            pid: self.pid as i32,
            start: self.process.started_ticks(),
        }
    }

    pub(crate) fn executable(&self) -> io::Result<std::path::PathBuf> {
        self.process.executable()
    }

    /// Whether the pinned process exits within `timeout`. A daemon releases
    /// its lease before its process has finished exiting, so lease ownership
    /// alone does not prove the source has stopped.
    pub(crate) fn exited_within(&self, timeout: std::time::Duration) -> io::Result<bool> {
        self.process.wait_for_exit(timeout)
    }
}

impl LeaseHandoff {
    #[cfg_attr(
        target_os = "macos",
        allow(dead_code, reason = "Darwin updater wiring is separate")
    )]
    pub(super) fn descriptor(&self) -> BorrowedFd<'_> {
        use std::os::fd::AsFd;
        self.lock.as_fd()
    }

    pub(crate) fn duplicate_for_recovery(&self) -> io::Result<File> {
        self.lock.try_clone()
    }
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn wait(paths: &RuntimePaths, expected_pid: u32) -> Result<Self, PlatformError> {
        Self::wait_cancellable(paths, expected_pid, &AtomicBool::new(false))?
            .ok_or_else(|| io::Error::other("daemon lease wait cancelled").into())
    }

    /// The caller must join the polling thread before abandoning the handoff.
    /// Cancellation never leaves a kernel flock waiter that could acquire later.
    pub(crate) fn wait_cancellable(
        paths: &RuntimePaths,
        expected_pid: u32,
        cancelled: &AtomicBool,
    ) -> Result<Option<Self>, PlatformError> {
        let lock = open_lock(paths)?;
        loop {
            if cancelled.load(Ordering::Acquire) {
                return Ok(None);
            }
            // SAFETY: a live validated regular file; acquisition never blocks.
            if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                if cancelled.load(Ordering::Acquire) {
                    return Ok(None);
                }
                break;
            }
            let error = io::Error::last_os_error();
            match error.kind() {
                io::ErrorKind::Interrupted => continue,
                io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(20))
                }
                _ => return Err(error.into()),
            }
        }
        validate_inode(&lock, paths)?;
        if let Ok(stored) = read_lock_metadata::<StoredLockMetadata>(&lock)
            && stored.pid != expected_pid
        {
            eprintln!(
                "daemon lease metadata changed: expected process {expected_pid}, found process {}",
                stored.pid
            );
        }
        Ok(Some(Self { lock }))
    }

    /// Reserve a stopped runtime for recovery. An exclusive owner is
    /// reported immediately, and a shared status probe gets a short retry.
    pub(crate) fn try_acquire(paths: &RuntimePaths) -> Result<Option<Self>, PlatformError> {
        let lock = open_lock(paths)?;
        if !super::try_reserve_inventory_lease(&lock, std::thread::sleep)? {
            return Ok(None);
        }
        validate_inode(&lock, paths)?;
        Ok(Some(Self { lock }))
    }

    pub fn inherit(&self, command: &mut Command) -> io::Result<()> {
        forward(
            command,
            clone_for_forward(&self.lock)?,
            DAEMON_LEASE_FD,
            self.lock.as_raw_fd() == DAEMON_LEASE_FD,
        )
    }

    /// Shells preserve this low descriptor while running the verified
    /// installer; only its explicit daemon commands forward it to fd 199.
    pub fn inherit_for_installer(&self, command: &mut Command) -> io::Result<()> {
        forward(
            command,
            clone_for_forward(&self.lock)?,
            INSTALLER_LEASE_FD,
            true,
        )
    }
}

// Forwarding runs after the installer's asset and fence remaps. Keep every
// source above their reserved slots so one hook cannot overwrite another.
fn clone_for_forward(lock: &File) -> io::Result<File> {
    let descriptor = unsafe { libc::fcntl(lock.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 200) };
    if descriptor < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: successful F_DUPFD_CLOEXEC returned a fresh owned descriptor.
    Ok(unsafe { File::from_raw_fd(descriptor) })
}

fn open_lock(paths: &RuntimePaths) -> Result<File, PlatformError> {
    let directory = fs::symlink_metadata(&paths.directory)?;
    validate_owner(&paths.directory, &directory, current_uid())?;
    if !directory.is_dir() || directory.mode() & 0o022 != 0 {
        return Err(io::Error::other("unsafe daemon runtime directory").into());
    }
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(LOCK_OPEN_FLAGS | libc::O_CLOEXEC)
        .open(&paths.lock)?;
    validate_lock_file(&paths.lock, &lock.metadata()?, current_uid())?;
    Ok(lock)
}

fn validate_inode(lock: &File, paths: &RuntimePaths) -> Result<(), PlatformError> {
    let actual = lock.metadata()?;
    validate_lock_file(&paths.lock, &actual, current_uid())?;
    let expected = fs::symlink_metadata(&paths.lock)?;
    validate_lock_file(&paths.lock, &expected, current_uid())?;
    if actual.dev() != expected.dev() || actual.ino() != expected.ino() {
        return Err(io::Error::other("daemon inherited a different lease inode").into());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub(super) fn validate_inherited(lock: &File, paths: &RuntimePaths) -> Result<(), PlatformError> {
    validate_inode(lock, paths)?;
    // fdinfo describes this exact open-file description, including locks
    // inherited from another PID. Contention alone could be someone else's lock.
    if !crate::flock::description_holds_exclusive_lock(lock)? {
        return Err(io::Error::other("daemon inherited an unheld lease descriptor").into());
    }
    // SAFETY: the validated descriptor must itself own the exclusive flock.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(io::Error::other("daemon inherited a lease held by another process").into());
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub(super) fn validate_inherited(lock: &File, paths: &RuntimePaths) -> Result<(), PlatformError> {
    validate_inode(lock, paths)?;
    crate::flock::verify_inherited_exclusive(lock)?;
    validate_inode(lock, paths)
}

/// Verify that a supervisor-handed daemon lease descriptor holds the exclusive
/// lock on `paths.lock` and records a prior live daemon session.
#[cfg(all(target_os = "macos", feature = "host"))]
pub fn validate_supervised_lease(lock: &File, paths: &RuntimePaths) -> Result<(), PlatformError> {
    validate_inherited(lock, paths)?;
    let (proof, pid) = recorded_owner(lock).map_err(|error| {
        io::Error::other(format!(
            "supervised daemon lease carries no prior owner record: {error}"
        ))
    })?;
    if pid <= 1 || !proof.is_complete() {
        return Err(
            io::Error::other("supervised daemon lease carries an incomplete owner record").into(),
        );
    }
    Ok(())
}

fn read_inherited() -> io::Result<Option<File>> {
    let Some(value) = env::var_os(DAEMON_LEASE_ENV) else {
        return Ok(None);
    };
    let descriptor = if value == "199" {
        DAEMON_LEASE_FD
    } else if value == "3" {
        INSTALLER_LEASE_FD
    } else {
        return Err(io::Error::other("invalid daemon lease descriptor"));
    };
    // SAFETY: check existence before borrowing; clone gives this caller ownership.
    if unsafe { libc::fcntl(descriptor, libc::F_GETFD) } == -1 {
        return Err(io::Error::last_os_error());
    }
    let lock = File::from(unsafe { BorrowedFd::borrow_raw(descriptor) }.try_clone_to_owned()?);
    let paths = RuntimePaths::discover().map_err(io::Error::other)?;
    validate_inherited(&lock, &paths).map_err(io::Error::other)?;
    // SAFETY: this reserved descriptor is startup authority owned by this
    // process. No other code may close it before take_inherited_lease.
    if unsafe { libc::fcntl(descriptor, libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
        return Err(io::Error::last_os_error());
    }
    drop(lock);
    // SAFETY: the checked original startup descriptor transfers ownership once
    // into the process-wide cache; subsequent calls only borrow or clone it.
    Ok(Some(unsafe { File::from_raw_fd(descriptor) }))
}

fn inherited_cache() -> io::Result<&'static Mutex<Option<File>>> {
    INHERITED_LEASE
        .get_or_init(|| read_inherited().map(Mutex::new))
        .as_ref()
        .map_err(|error| io::Error::new(error.kind(), error.to_string()))
}

/// Called at CLI startup, before any child can inherit the reserved slot.
pub fn initialize_inherited_lease() -> io::Result<()> {
    crate::upgrade::recovery::initialize_inherited()?;
    inherited_cache().map(|_| ())
}

fn inherited() -> io::Result<Option<(File, bool)>> {
    inherited_cache()?
        .lock()
        .map_err(|_| io::Error::other("daemon startup reservation is unavailable"))?
        .as_ref()
        .map(|lock| {
            Ok((
                clone_for_forward(lock)?,
                lock.as_raw_fd() == DAEMON_LEASE_FD,
            ))
        })
        .transpose()
}

#[cfg(feature = "host")]
pub fn clone_inherited_lease() -> io::Result<Option<File>> {
    inherited().map(|lease| lease.map(|(lock, _)| lock))
}

pub fn has_inherited_lease() -> io::Result<bool> {
    Ok(inherited_cache()?
        .lock()
        .map_err(|_| io::Error::other("daemon startup reservation is unavailable"))?
        .is_some())
}

/// Forward only the ordinary daemon reservation. Maintenance and downgrade
/// helpers use this path and must never receive update recovery authority.
pub fn inherit_daemon_lease(command: &mut Command) -> io::Result<()> {
    crate::upgrade::recovery::initialize_inherited()?;
    command.env_remove(crate::upgrade::recovery::RECOVERY_FD_ENV);
    if let Some((lock, inherited_slot)) = inherited()? {
        forward(command, lock, DAEMON_LEASE_FD, inherited_slot)?;
    }
    Ok(())
}

/// Only the selected daemon executable may receive the recovery bundle.
/// Call after descriptor sealing and the ordinary daemon admission hook.
pub(crate) fn inherit_target_daemon_lease(command: &mut Command) -> io::Result<()> {
    inherit_daemon_lease(command)?;
    crate::upgrade::recovery::forward_target_daemon(command)
}

/// Consume startup authority before any diagnostics/runtime threads exist.
/// # Safety
/// The caller must be the single-threaded daemon entry point.
#[cfg(feature = "host")]
pub unsafe fn take_inherited_lease() -> io::Result<Option<File>> {
    crate::upgrade::recovery::initialize_inherited()?;
    // The cache owns and seals recovery descriptors before any thread or
    // provider child exists. The daemon must not export their marker to its
    // ordinary children after it consumes the one-shot startup authority.
    unsafe { env::remove_var(crate::upgrade::recovery::RECOVERY_FD_ENV) };
    let lock = inherited_cache()?
        .lock()
        .map_err(|_| io::Error::other("daemon startup reservation is unavailable"))?
        .take();
    if lock.is_some() {
        // SAFETY: caller guarantees exclusive environment access; the reserved
        // original is owned by the returned File. All retained copies use CLOEXEC.
        unsafe { env::remove_var(DAEMON_LEASE_ENV) };
    }
    Ok(lock)
}

fn forward(command: &mut Command, lock: File, target: i32, inherited_slot: bool) -> io::Result<()> {
    if !inherited_slot
        && lock.as_raw_fd() != target
        && unsafe { libc::fcntl(target, libc::F_GETFD) } != -1
    {
        return Err(io::Error::from_raw_os_error(libc::EBUSY));
    }
    command.env(DAEMON_LEASE_ENV, target.to_string());
    // SAFETY: only descriptor syscalls after fork. Capturing the File keeps
    // the source alive until spawn; this hook follows descriptor sealing.
    unsafe {
        command.pre_exec(move || {
            if !inherited_slot
                && lock.as_raw_fd() != target
                && libc::fcntl(target, libc::F_GETFD) != -1
            {
                return Err(io::Error::from_raw_os_error(libc::EBUSY));
            }
            if libc::dup2(lock.as_raw_fd(), target) == -1
                || libc::fcntl(target, libc::F_SETFD, 0) == -1
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(())
}

/// Kernel lock ownership, including contenders that have not written metadata.
pub(crate) fn holder_pid(paths: &RuntimePaths) -> io::Result<Option<i32>> {
    let metadata = fs::symlink_metadata(&paths.lock)?;
    crate::flock::holder_pid(Path::new("/proc"), &metadata)?
        .map(|pid| {
            i32::try_from(pid).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
        })
        .transpose()
}

/// Recheck a previously discovered contender against its own descriptor.
pub(crate) fn holder_still_owns(
    paths: &RuntimePaths,
    holder: i32,
    proc_root: &Path,
) -> io::Result<bool> {
    #[cfg(target_os = "linux")]
    {
        let metadata = fs::symlink_metadata(&paths.lock)?;
        let process = proc_root.join(holder.to_string());
        match crate::flock::process_owns_lock(&process, holder as u32, &metadata) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            result => result,
        }
    }
    #[cfg(target_os = "macos")]
    {
        let _ = proc_root;
        Ok(holder_pid(paths)? == Some(holder))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Arc;

    #[cfg(target_os = "macos")]
    #[test]
    fn inherited_lease_requires_the_exact_exclusive_description() {
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let paths = RuntimePaths {
            socket: root.path().join("cagentsd.sock"),
            lock: root.path().join("cagentsd.lock"),
            directory: root.path().to_owned(),
        };
        let original = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&paths.lock)
            .unwrap();
        let unrelated = open_lock(&paths).unwrap();
        assert!(validate_inherited(&original, &paths).is_err());
        // SAFETY: original is a live regular file, and this call never blocks.
        assert_eq!(
            unsafe { libc::flock(original.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        let inherited = original.try_clone().unwrap();
        assert!(validate_inherited(&inherited, &paths).is_ok());
        assert!(validate_inherited(&unrelated, &paths).is_err());
        assert!(LeaseHandoff::try_acquire(&paths).unwrap().is_none());
        drop(original);
        assert!(validate_inherited(&inherited, &paths).is_ok());
        assert!(LeaseHandoff::try_acquire(&paths).unwrap().is_none());
        // A sibling test that forks meanwhile holds its own copy of this
        // description until exec, so release it as an owner does, by unlocking
        // the description rather than only closing this descriptor.
        inherited.unlock().unwrap();
        drop(inherited);
        assert!(LeaseHandoff::try_acquire(&paths).unwrap().is_some());
    }

    #[test]
    fn lease_handoff_cancelled_waiter_is_joined_before_source_releases_lock() {
        // Other tests can fork while this description is held. Their children
        // briefly share it until exec closes CLOEXEC descriptors, obscuring
        // whether this waiter's final close released the reservation.
        if !crate::daemon::isolated_handoff_coordinator() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let paths = RuntimePaths {
            socket: root.path().join("cagentsd.sock"),
            lock: root.path().join("cagentsd.lock"),
            directory: root.path().to_owned(),
        };
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&paths.lock)
            .unwrap();
        assert_eq!(
            unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        let cancelled = Arc::new(AtomicBool::new(false));
        let waiter_cancelled = cancelled.clone();
        let waiter_paths = paths.clone();
        let waiter = std::thread::spawn(move || {
            LeaseHandoff::wait_cancellable(&waiter_paths, std::process::id(), &waiter_cancelled)
        });
        cancelled.store(true, Ordering::Release);
        assert!(waiter.join().unwrap().unwrap().is_none());
        // Joining completes while the source still owns the lock. Nothing can
        // wake later and steal a replacement daemon's reservation.
        assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_UN) }, 0);
        let replacement = LeaseHandoff::wait(&paths, std::process::id()).unwrap();
        assert!(HostLease::is_held(&paths).unwrap());
        drop(replacement);
        assert!(!HostLease::is_held(&paths).unwrap());
    }
}
