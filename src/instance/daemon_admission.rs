//! Serialize direct daemon admission with window publication and reviewed handoff.
//! Capability bytes are trusted only inside an authenticated live slot lease.
use super::*;
use serde::{Deserialize, Serialize};
use std::{
    os::unix::{fs::FileExt, process::CommandExt},
    thread,
    time::Instant,
};

pub const DAEMON_FENCE_ENV: &str = "CAGENTS_DAEMON_LAUNCH_FENCE_FD";
const DAEMON_FENCE_FD: i32 = 198;
const MAX_CAPABILITY_BYTES: usize = 512;

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct ProcessIdentity {
    pid: u32,
    started_ticks: u64,
    boot_id: crate::model::BootId,
    executable_device: u64,
    executable_inode: u64,
}

impl ProcessIdentity {
    /// `started_ticks` is the start time in clock ticks since boot on Linux.
    #[cfg(target_os = "linux")]
    fn read(pid: u32) -> io::Result<Self> {
        let root = Path::new("/proc").join(pid.to_string());
        let stat = fs::read_to_string(root.join("stat"))?;
        let started_ticks = stat
            .rsplit_once(')')
            .and_then(|(_, fields)| fields.split_whitespace().nth(19))
            .and_then(|value| value.parse().ok())
            .ok_or_else(|| io::Error::other("window process start identity is unavailable"))?;
        let executable = fs::metadata(root.join("exe"))?;
        Ok(Self {
            pid,
            started_ticks,
            boot_id: crate::daemon::read_boot_id()?,
            executable_device: executable.dev(),
            executable_inode: executable.ino(),
        })
    }

    /// `started_ticks` counts `mach_absolute_time` ticks since boot on Darwin,
    /// where Linux counts clock ticks; identities are only compared.
    /// Darwin names the executable by path, so replacing it on disk changes
    /// the identity, unlike Linux's `exe` link; self-update, the one flow that
    /// replaces a running window's executable, is refused there.
    #[cfg(target_os = "macos")]
    fn read(pid: u32) -> io::Result<Self> {
        let process = crate::pinned_process::PinnedProcess::open(pid)?;
        let executable = fs::metadata(process.executable()?)?;
        let started_ticks = process.started_ticks();
        // The executable was read while the pin's process still ran.
        if process.exited()? {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        }
        Ok(Self {
            pid,
            started_ticks,
            boot_id: crate::daemon::read_boot_id()?,
            executable_device: executable.dev(),
            executable_inode: executable.ino(),
        })
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct WindowCapability {
    format: u8,
    protocol: u16,
    owner: ProcessIdentity,
}

pub(super) fn publish_capability(lease: &mut File) -> io::Result<()> {
    let metadata = lease.metadata()?;
    validate_private_file(&metadata)?;
    let capability = WindowCapability {
        format: 1,
        protocol: crate::terminal_ipc::PROTOCOL_VERSION,
        owner: ProcessIdentity::read(process::id())?,
    };
    let bytes = serde_json::to_vec(&capability).map_err(io::Error::other)?;
    if bytes.len() > MAX_CAPABILITY_BYTES {
        return Err(io::Error::other("window capability exceeds its limit"));
    }
    // The caller owns both the slot EX lease and shared publication fence.
    // Old code can leave bytes behind: lifetime identity makes those stale.
    lease.set_len(0)?;
    lease.write_all_at(&bytes, 0)?;
    lease.sync_all()
}

/// The process a window recorded in its lease when it took the lease. It is
/// only a candidate: the bytes can be stale, mid-publication or another user's
/// claim, so the caller must still prove the lock is that process's.
pub(super) fn recorded_owner(lease: &File) -> Option<RecordedOwner> {
    let length = lease.metadata().ok()?.len();
    if length == 0 || length > MAX_CAPABILITY_BYTES as u64 {
        return None;
    }
    let mut bytes = vec![0; length as usize];
    lease.read_exact_at(&mut bytes, 0).ok()?;
    let capability: WindowCapability = serde_json::from_slice(&bytes).ok()?;
    Some(RecordedOwner(capability.owner))
}

/// The identity a window recorded for itself in its lease.
pub(super) struct RecordedOwner(ProcessIdentity);

impl RecordedOwner {
    pub(super) fn pid(&self) -> u32 {
        self.0.pid
    }

    /// Whether `process` is the one recorded: the same pid, started at the
    /// same instant of this boot. A process that inherited the lease from the
    /// window, or took its number after it, is not.
    #[cfg(target_os = "macos")]
    pub(super) fn names(&self, process: &crate::pinned_process::PinnedProcess) -> io::Result<bool> {
        Ok(process.pid() == self.0.pid
            && process.started_ticks() == self.0.started_ticks
            && crate::daemon::read_boot_id()? == self.0.boot_id)
    }
}

fn validate_private_file(metadata: &fs::Metadata) -> io::Result<()> {
    if !metadata.is_file()
        || metadata.uid() != current_uid()
        || metadata.mode() & 0o077 != 0
        || metadata.nlink() != 1
    {
        return Err(io::Error::other(
            "invalid background service admission lease",
        ));
    }
    Ok(())
}

/// Own locks explicitly unlock at scope exit; inherited descriptors only close.
/// In particular, a child must never unlock its parent's shared description.
pub(crate) enum LaunchFence {
    Owned(OwnedLock),
    Inherited { file: File, descriptor: i32 },
}
impl LaunchFence {
    fn file(&self) -> &File {
        match self {
            Self::Owned(lock) => lock,
            Self::Inherited { file, .. } => file,
        }
    }
    pub(crate) fn recovery() -> io::Result<Self> {
        if let Some((file, descriptor)) = inherited_fence()? {
            Ok(Self::Inherited { file, descriptor })
        } else {
            recovery_launch_fence().map(Self::Owned)
        }
    }
    pub(crate) fn inherit(&self, command: &mut process::Command) -> io::Result<()> {
        let inherited = match self {
            Self::Inherited { descriptor, .. } => Some(*descriptor),
            Self::Owned(_) => None,
        };
        forward_fence(command, self.file().try_clone()?, inherited)
    }
}

fn fence_path() -> io::Result<PathBuf> {
    Ok(fence_path_in(&runtime_directory()?))
}

pub(super) fn fence_path_in(runtime: &Path) -> PathBuf {
    runtime.join(format!("{APPLICATION_LOCK_FILE}.update"))
}

/// Beside the launch fence. A dot keeps it out of the window slot namespace.
fn declaration_path_in(runtime: &Path) -> PathBuf {
    runtime.join(format!("{APPLICATION_LOCK_FILE}.update.admission"))
}

/// How long an admission waits out starting windows' momentary probes of its
/// declaration before it proceeds undeclared.
#[cfg(any(feature = "host", test))]
const DECLARATION_PATIENCE: Duration = Duration::from_millis(250);
/// How often a starting window checks whether an admission has finished.
const ADMISSION_POLL: Duration = Duration::from_millis(50);
/// A starting window waits for an admission as long as the daemon may take to
/// start, plus this allowance for its listener to become ready.
const ADMISSION_WAIT_ALLOWANCE: Duration = Duration::from_secs(10);

/// The exclusive launch fence, held to admit a daemon, to let another take its
/// place or to verify windows rather than to install an update.
///
/// The fence alone cannot say why it is held, and a starting window used to
/// read every exclusive holder as an update. Each admission therefore also
/// holds a shared lock on a declaration file for as long as it holds the
/// fence. A window that finds the fence held takes that declaration
/// exclusively: if it can, no admission holds the fence, so the holder is an
/// update; if it cannot, an admission does, and the window waits for it.
/// Holders that predate the declaration still read as updates.
#[cfg(any(feature = "host", test))]
pub struct AdmissionFence {
    // Fields drop in order: the fence is released before its declaration, so
    // a window can never find this admission's fence undeclared.
    fence: OwnedLock,
    declaration: Option<OwnedLock>,
}

/// An [`AdmissionFence`] on its way to the process that goes on with it. The
/// fence stays held as long as anybody has a copy, so closing one frees nothing
/// that another still holds.
#[cfg(any(feature = "host", test))]
#[derive(Debug)]
pub struct PassedFence {
    pub fence: std::os::fd::OwnedFd,
    /// Without it, windows that start take whoever has the fence for an update.
    pub declaration: Option<std::os::fd::OwnedFd>,
}

#[cfg(any(feature = "host", test))]
impl AdmissionFence {
    /// # Errors
    ///
    /// [`WouldBlock`](io::ErrorKind::WouldBlock) while anybody else holds it: an
    /// update, another admission, or a window for the moment it opens.
    pub fn acquire() -> io::Result<Self> {
        Self::acquire_in(&runtime_directory()?)
    }

    pub(super) fn acquire_in(runtime: &Path) -> io::Result<Self> {
        // Declare before taking the fence: a window must never see it held by
        // this admission without the declaration.
        let declaration = declare_admission(runtime);
        let fence = owned_lock(&fence_path_in(runtime), libc::LOCK_EX | libc::LOCK_NB)?;
        Ok(Self { fence, declaration })
    }

    /// Leaves the fence, still held, to whoever is given this.
    pub fn pass_on(self) -> PassedFence {
        PassedFence {
            fence: self.fence.into_file().into(),
            declaration: self
                .declaration
                .map(|declaration| declaration.into_file().into()),
        }
    }

    /// Goes on with the fence of another process.
    ///
    /// # Errors
    ///
    /// It isn't this installation's fence, or it was freed and somebody else
    /// has it now.
    fn go_on_with(passed: PassedFence, runtime: &Path) -> io::Result<Self> {
        let fence = File::from(passed.fence);
        validate_fence_inode(&fence)?;
        Ok(Self {
            // Changes nothing while it is held, as it is meant to be.
            fence: owned_file_lock(fence, libc::LOCK_EX | libc::LOCK_NB)?,
            declaration: passed
                .declaration
                .map(|declaration| OwnedLock::held(declaration.into()))
                .or_else(|| declare_admission(runtime)),
        })
    }
}

/// The runtime directories whose launch fence this process holds to check the
/// windows for a worktree removal. The fence is taken and released under this
/// lock, so whoever holds it knows whether an exclusive holder is this process.
#[cfg(any(feature = "host", test))]
static WORKTREE_CHECKS: std::sync::Mutex<std::collections::BTreeSet<PathBuf>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

#[cfg(any(feature = "host", test))]
fn worktree_checks() -> std::sync::MutexGuard<'static, std::collections::BTreeSet<PathBuf>> {
    WORKTREE_CHECKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// An admission that keeps new windows out while the running daemon checks the
/// open ones for a worktree removal. The daemon knows it for its own, and so
/// never takes it for an update.
#[cfg(any(feature = "host", test))]
pub(crate) struct WorktreeFence {
    admission: Option<AdmissionFence>,
    runtime: PathBuf,
}

#[cfg(any(feature = "host", test))]
impl WorktreeFence {
    #[cfg(feature = "host")]
    pub(super) fn acquire() -> io::Result<Self> {
        Self::acquire_in(&runtime_directory()?)
    }

    fn acquire_in(runtime: &Path) -> io::Result<Self> {
        // Declaring can wait for a window's probe; do that before the lock.
        let declaration = declare_admission(runtime);
        let mut checks = worktree_checks();
        let fence = owned_lock(&fence_path_in(runtime), libc::LOCK_EX | libc::LOCK_NB)?;
        checks.insert(runtime.to_owned());
        Ok(Self {
            admission: Some(AdmissionFence { fence, declaration }),
            runtime: runtime.to_owned(),
        })
    }
}

#[cfg(any(feature = "host", test))]
impl Drop for WorktreeFence {
    fn drop(&mut self) {
        let mut checks = worktree_checks();
        drop(self.admission.take());
        checks.remove(&self.runtime);
    }
}

/// What `probe` finds at the launch fence, or `None` while this process itself
/// holds it for a worktree check, when no update can. `probe` must not block:
/// no such check starts or ends while it runs.
pub(super) fn probe_foreign_fence<T>(
    runtime: &Path,
    probe: impl FnOnce(&Path) -> io::Result<T>,
) -> io::Result<Option<T>> {
    #[cfg(any(feature = "host", test))]
    let checks = worktree_checks();
    #[cfg(any(feature = "host", test))]
    if checks.contains(runtime) {
        return Ok(None);
    }
    probe(&fence_path_in(runtime)).map(Some)
}

/// Starting windows hold the declaration exclusively only for the moment it
/// takes them to check the fence. A declaration that is still unavailable
/// after that, or cannot be opened at all, is not worth refusing the admission
/// over: undeclared, it reads as an update, which is what every holder looked
/// like before declarations existed.
#[cfg(any(feature = "host", test))]
fn declare_admission(runtime: &Path) -> Option<OwnedLock> {
    let deadline = Instant::now() + DECLARATION_PATIENCE;
    loop {
        match owned_lock(&declaration_path_in(runtime), libc::LOCK_SH | libc::LOCK_NB) {
            Ok(declaration) => return Some(declaration),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    tracing::warn!("admission proceeds undeclared: a window probe outlasted it");
                    return None;
                }
                thread::sleep(Duration::from_millis(1));
            }
            Err(error) => {
                tracing::warn!(%error, "admission proceeds undeclared");
                return None;
            }
        }
    }
}

/// Who holds the launch fence, as a starting window sees it.
enum FenceHolder {
    /// Nobody exclusive: this shared hold now admits the window.
    Nobody(OwnedLock),
    /// A starting daemon, or a check of the running windows.
    Admission,
    /// An update, or a holder too old to declare an admission.
    Update,
}

fn fence_holder(runtime: &Path) -> io::Result<FenceHolder> {
    let fence = fence_path_in(runtime);
    match owned_lock(&fence, libc::LOCK_SH | libc::LOCK_NB) {
        Ok(lock) => return Ok(FenceHolder::Nobody(lock)),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
        Err(error) => return Err(error),
    }
    // Every admission keeps its declaration for as long as it holds the
    // fence. While this probe excludes them all, a held fence is an update.
    let _probe = match owned_lock(&declaration_path_in(runtime), libc::LOCK_EX | libc::LOCK_NB) {
        Ok(probe) => probe,
        // An admission, or another starting window's probe: look again.
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
            return Ok(FenceHolder::Admission);
        }
        // Evidence that cannot be read never turns an update into a wait.
        Err(_) => return Ok(FenceHolder::Update),
    };
    match owned_lock(&fence, libc::LOCK_SH | libc::LOCK_NB) {
        Ok(lock) => Ok(FenceHolder::Nobody(lock)),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(FenceHolder::Update),
        Err(error) => Err(error),
    }
}

/// Whether a starting daemon whose launch-fence acquisition got `WouldBlock`
/// may wait and retry rather than failing at once.
///
/// An inherited installer or recovery fence never retries a failed upgrade,
/// and an undeclared update fence or unreadable runtime fails immediately.
/// Another declared admission, a starting window's shared hold, or a holder
/// that just released the fence may be waited out.
#[cfg(feature = "host")]
#[doc(hidden)]
pub fn admission_may_wait_for_fence() -> bool {
    !has_inherited_fence()
        && runtime_directory().is_ok_and(|runtime| admission_may_wait_for_fence_in(&runtime))
}

#[cfg(any(feature = "host", test))]
fn admission_may_wait_for_fence_in(runtime: &Path) -> bool {
    matches!(
        fence_holder(runtime),
        Ok(FenceHolder::Admission | FenceHolder::Nobody(_))
    )
}

/// Whether an ordinary launch at this instance's local socket would compete
/// with an update. A daemon admission remains waitable; only authenticated
/// inherited authority may start a daemon through an update's own fence.
pub(crate) fn daemon_launch_is_updating(socket: &Path) -> io::Result<bool> {
    let Some(runtime) = runtime_base()? else {
        return Ok(false);
    };
    if socket
        != runtime
            .join(runtime_subdirectory())
            .join(crate::terminal_ipc::SOCKET_FILE_NAME)
    {
        return Ok(false);
    }
    let runtime = runtime_directory()?;
    if inherited_fence()?.is_some() {
        return Ok(false);
    }
    Ok(matches!(fence_holder(&runtime)?, FenceHolder::Update))
}

/// The daemon did not finish its admission within a starting window's wait.
#[derive(Debug, Error)]
pub struct DaemonStillStarting {
    waited: Duration,
}

impl std::fmt::Display for DaemonStillStarting {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("the cagents background service is still starting")?;
        // A caller that does not wait has nothing worth counting.
        if self.waited >= Duration::from_secs(1) {
            write!(formatter, " after {} seconds", self.waited.as_secs())?;
        }
        formatter.write_str(
            "; try again in a moment, or run `cagents daemon status` to see what it is doing",
        )
    }
}

/// How long a starting window waits for a daemon admission.
pub(crate) fn admission_wait_timeout() -> Duration {
    // A daemon restoring an upgrade checkpoint may take as long as its
    // inventory allows. An unreadable checkpoint fails that daemon anyway.
    crate::upgrade::handoff::startup_timeout().unwrap_or(crate::upgrade::handoff::STARTUP_BASE)
        + ADMISSION_WAIT_ALLOWANCE
}

/// Take the launch fence shared, waiting while an admission holds it.
///
/// An update still ends the attempt at once with [`UpdateInProgress`]; an
/// admission that outlasts `timeout` ends it with [`DaemonStillStarting`].
/// `waiting` hears each check that finds an admission still holding the
/// fence, with the time waited so far.
pub(super) fn shared_launch_fence(
    runtime: &Path,
    timeout: Duration,
    waiting: &mut dyn FnMut(Duration),
) -> io::Result<OwnedLock> {
    let started = Instant::now();
    loop {
        match fence_holder(runtime)? {
            FenceHolder::Nobody(lock) => return Ok(lock),
            FenceHolder::Update => {
                return Err(io::Error::new(io::ErrorKind::WouldBlock, UpdateInProgress));
            }
            FenceHolder::Admission => {}
        }
        let waited = started.elapsed();
        if waited >= timeout {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                DaemonStillStarting { waited },
            ));
        }
        waiting(waited);
        thread::sleep(ADMISSION_POLL.min(timeout - waited));
    }
}

fn validate_fence_inode(file: &File) -> io::Result<fs::Metadata> {
    let actual = file.metadata()?;
    validate_private_file(&actual)?;
    let expected = fs::symlink_metadata(fence_path()?)?;
    if !expected.is_file() || actual.dev() != expected.dev() || actual.ino() != expected.ino() {
        return Err(io::Error::other(
            "background service inherited a different launch fence",
        ));
    }
    Ok(actual)
}

/// Read fdinfo on this exact description, not a PID-file claim or contention
/// on another descriptor. An inherited flock retains its original owner's PID.
#[cfg(target_os = "linux")]
fn validate_fence(file: &File) -> io::Result<()> {
    let actual = validate_fence_inode(file)?;
    if !holds_flock(file, actual.ino())? {
        return Err(io::Error::other(
            "background service inherited an unheld launch fence description",
        ));
    }
    Ok(())
}

/// Darwin's updater forwards its existing exclusive launch fence. It cannot
/// use the Linux path that verifies and then upgrades an inherited SH flock.
#[cfg(target_os = "macos")]
fn validate_fence(file: &File) -> io::Result<()> {
    validate_fence_inode(file)?;
    crate::flock::verify_inherited_exclusive(file)?;
    validate_fence_inode(file).map(drop)
}

/// Whether this exact open description holds a whole-file flock on `inode`.
#[cfg(target_os = "linux")]
fn holds_flock(file: &File, inode: u64) -> io::Result<bool> {
    let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd()))?;
    Ok(info
        .lines()
        .filter_map(|line| line.strip_prefix("lock:"))
        .any(|line| {
            let fields: Vec<_> = line.split_whitespace().collect();
            fields.len() == 8
                && fields[1..3] == ["FLOCK", "ADVISORY"]
                && matches!(fields[3], "READ" | "WRITE")
                && fields[6..8] == ["0", "EOF"]
                && fields[5]
                    .rsplit(':')
                    .next()
                    .and_then(|inode| inode.parse::<u64>().ok())
                    == Some(inode)
        }))
}

fn inherited_fence() -> io::Result<Option<(File, i32)>> {
    use std::os::fd::BorrowedFd;
    let descriptor = if let Some(value) = env::var_os(DAEMON_FENCE_ENV) {
        if value != "198" {
            return Err(io::Error::other(
                "invalid background service launch fence descriptor",
            ));
        }
        DAEMON_FENCE_FD
    } else if env::var_os(INSTALL_GUARD_ENV).is_some() {
        validate_stage_guard()?;
        INSTALL_GUARD_FD
    } else {
        return Ok(None);
    };
    // SAFETY: F_GETFD checks existence before borrowing and cloning.
    if unsafe { libc::fcntl(descriptor, libc::F_GETFD) } == -1 {
        return Err(io::Error::last_os_error());
    }
    let file = File::from(unsafe { BorrowedFd::borrow_raw(descriptor) }.try_clone_to_owned()?);
    validate_fence(&file)?;
    Ok(Some((file, descriptor)))
}

fn forward_fence(
    command: &mut process::Command,
    file: File,
    inherited: Option<i32>,
) -> io::Result<()> {
    let fd = file.as_raw_fd();
    // Do not overwrite an unrelated inherited resource in the reserved slot.
    if fd != DAEMON_FENCE_FD
        && inherited != Some(DAEMON_FENCE_FD)
        && unsafe { libc::fcntl(DAEMON_FENCE_FD, libc::F_GETFD) } != -1
    {
        return Err(io::Error::from_raw_os_error(libc::EBUSY));
    }
    command.env(DAEMON_FENCE_ENV, DAEMON_FENCE_FD.to_string());
    // Capture File itself so the source remains alive through spawn. This hook
    // follows descriptor sealing and restores only the authenticated authority.
    unsafe {
        command.pre_exec(move || {
            let fd = file.as_raw_fd();
            if fd != DAEMON_FENCE_FD && libc::dup2(fd, DAEMON_FENCE_FD) == -1 {
                return Err(io::Error::last_os_error());
            }
            if libc::fcntl(DAEMON_FENCE_FD, libc::F_SETFD, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(())
}

/// Whether an installer or a recovery launcher runs this program, under its
/// own fence.
pub(crate) fn has_inherited_fence() -> bool {
    [DAEMON_FENCE_ENV, INSTALL_GUARD_ENV]
        .iter()
        .any(|fence| env::var_os(fence).is_some())
}

pub fn inherit_daemon_fence(command: &mut process::Command) -> io::Result<()> {
    if let Some((file, descriptor)) = inherited_fence()? {
        forward_fence(command, file, Some(descriptor))?;
        #[cfg(target_os = "linux")]
        if let Some(target) = env::var_os(crate::install_guard::INSTALL_CANDIDATE_DAEMON_ENV) {
            command.env(crate::install_guard::INSTALL_CANDIDATE_DAEMON_ENV, target);
        }
    }
    Ok(())
}

/// Acquire before mutable daemon ownership/socket/store operations and keep
/// through listener readiness: no update runs, and no window opens, meanwhile.
#[cfg(any(feature = "host", test))]
pub struct DaemonAdmissionGuard {
    _launch: DaemonLaunch,
    _legacy: Option<OwnedLock>,
    #[cfg(target_os = "macos")]
    _publication: Option<OwnedLock>,
}

#[cfg(any(feature = "host", test))]
enum DaemonLaunch {
    /// This daemon's own fence, declared as an admission while it is held.
    Owned { _fence: AdmissionFence },
    /// An installer's or recovery launcher's fence. It stays held after this
    /// daemon is ready, for that owner's own work, so it is never declared:
    /// a window opened meanwhile reports that owner's update.
    Inherited { _fence: LaunchFence },
}

#[cfg(any(feature = "host", test))]
impl DaemonAdmissionGuard {
    #[cfg(all(feature = "host", target_os = "linux"))]
    pub fn inherited_launch_fence(&self) -> bool {
        matches!(self._launch, DaemonLaunch::Inherited { .. })
    }

    pub fn acquire() -> io::Result<Self> {
        Self::acquire_after(None)
    }

    /// Goes on with the fence that the daemon before this one passed on, if it
    /// did.
    pub fn acquire_after(mut passed: Option<PassedFence>) -> io::Result<Self> {
        Self::acquire_with_publication(
            &mut passed,
            #[cfg(target_os = "macos")]
            false,
            #[cfg(target_os = "macos")]
            false,
        )
    }

    /// Goes on with the fence that the daemon before this one passed on,
    /// keeping `passed` intact if admission has to retry before taking it.
    #[cfg(feature = "host")]
    pub fn acquire_after_retryable(passed: &mut Option<PassedFence>) -> io::Result<Self> {
        Self::acquire_with_publication(
            passed,
            #[cfg(target_os = "macos")]
            false,
            #[cfg(target_os = "macos")]
            false,
        )
    }

    /// Goes on with the fence and runtime lease handed over by the supervisor
    /// for a trial update or rollback, admitting `current`, `next`, or
    /// `previous` while enforcing saved-state admission, mapped binary
    /// identity, and offline publication serialization. Keeps `passed` intact
    /// if Darwin admission returns an early retryable error.
    #[cfg(all(target_os = "macos", feature = "host"))]
    pub fn acquire_supervised(passed: &mut Option<PassedFence>) -> io::Result<Self> {
        Self::acquire_with_publication(passed, false, true)
    }

    #[doc(hidden)]
    #[cfg(all(target_os = "macos", feature = "host"))]
    pub fn acquire_for_standby(standby: &crate::daemon::standby::Activated) -> io::Result<Self> {
        let mut none = None;
        Self::acquire_with_publication(&mut none, standby.holds_darwin_publication(), false)
    }

    fn acquire_with_publication(
        passed: &mut Option<PassedFence>,
        #[cfg(target_os = "macos")] authenticated_publication: bool,
        #[cfg(target_os = "macos")] supervised: bool,
    ) -> io::Result<Self> {
        let runtime = runtime_directory()?;
        let inherited = inherited_fence()?;
        #[cfg(target_os = "macos")]
        let publication = if authenticated_publication {
            if inherited.is_none() {
                return Err(io::Error::other(
                    "The standby is missing its authenticated launch fence",
                ));
            }
            // Activated retains the same exclusive account description.
            None
        } else if inherited.is_some() {
            Some(crate::install_guard::admit_darwin_inherited_state_access()?)
        } else if supervised {
            crate::install_guard::admit_darwin_trial_state_access()?
        } else {
            crate::install_guard::admit_darwin_state_access()?
        };
        let launch = if let Some((file, descriptor)) = inherited {
            upgrade_fence(&file)?;
            // The clone keeps the description alive. Close this process's raw
            // reserved FD too, so daemon lifetime cannot extend the fence.
            unsafe {
                libc::close(descriptor);
            }
            DaemonLaunch::Inherited {
                _fence: LaunchFence::Inherited { file, descriptor },
            }
        } else {
            let passed = passed.take().and_then(|passed| {
                AdmissionFence::go_on_with(passed, &runtime)
                    .inspect_err(|error| {
                        tracing::warn!(%error, "the launch fence passed on to this daemon is of no use");
                    })
                    .ok()
            });
            DaemonLaunch::Owned {
                _fence: match passed {
                    Some(fence) => fence,
                    None => AdmissionFence::acquire_in(&runtime)?,
                },
            }
        };
        let legacy = hold_off_legacy_windows(&runtime)?;
        Ok(Self {
            _launch: launch,
            _legacy: legacy,
            #[cfg(target_os = "macos")]
            _publication: publication,
        })
    }
}

#[cfg(any(feature = "host", test))]
fn upgrade_fence(file: &File) -> io::Result<()> {
    // An SH→EX conversion is NOT atomic. On failure Linux can drop the
    // parent's SH lock: return immediately, before any startup mutation.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == -1 {
        return Err(io::Error::new(
            io::Error::last_os_error().kind(),
            "background service launch fence upgrade failed; recovery cancelled",
        ));
    }
    Ok(())
}

/// Shares the application lock as a window does, which keeps one from before
/// window slots, whose lock is exclusive, from opening until this daemon
/// serves. No open window keeps a daemon from starting. One that speaks another
/// protocol is told so when it connects, and one from before window slots runs
/// on with the lock it already has.
#[cfg(any(feature = "host", test))]
fn hold_off_legacy_windows(runtime: &Path) -> io::Result<Option<OwnedLock>> {
    match share_application_lock(runtime) {
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(None),
        lock => lock.map(Some),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "inherited launch fences are verified through /proc/self/fdinfo"
    )]
    fn update_launch_probe_requires_selected_socket_and_authenticated_inherited_authority() {
        const CHILD: &str = "CAGENTS_TEST_UPDATE_LAUNCH_AUTHORITY";
        if let Ok(mode) = env::var(CHILD) {
            let runtime = runtime_directory().unwrap();
            let socket = runtime
                .join(runtime_subdirectory())
                .join(crate::terminal_ipc::SOCKET_FILE_NAME);
            let update = UiUpdateGuard::acquire().unwrap();
            assert!(
                !daemon_launch_is_updating(
                    &runtime
                        .join("unrelated-instance")
                        .join(crate::terminal_ipc::SOCKET_FILE_NAME)
                )
                .unwrap(),
                "another endpoint must not borrow this runtime's update state"
            );
            if mode == "ordinary" {
                assert!(daemon_launch_is_updating(&socket).unwrap());
                return;
            }
            let descriptor = if mode == "197" { 197 } else { 198 };
            if mode != "invalid" {
                // SAFETY: this exact private subprocess owns its reserved FD.
                // It borrows the update's held open-file description and only
                // closes the duplicate; validation must not unlock the parent.
                unsafe {
                    assert_eq!(
                        libc::dup2(update.lock.as_ref().unwrap().as_raw_fd(), descriptor),
                        descriptor
                    );
                }
                assert!(!daemon_launch_is_updating(&socket).unwrap());
                unsafe { libc::close(descriptor) };
                assert!(
                    owned_lock(&fence_path_in(&runtime), libc::LOCK_SH | libc::LOCK_NB).is_err(),
                    "validating inherited authority must preserve the parent's fence"
                );
            } else {
                assert!(daemon_launch_is_updating(&socket).is_err());
            }
            return;
        }
        let name = std::thread::current().name().unwrap().to_owned();
        for mode in ["ordinary", "197", "198", "invalid"] {
            let runtime = tempfile::tempdir().unwrap();
            let mut command = process::Command::new(env::current_exe().unwrap());
            command
                .args(["--exact", &name, "--nocapture"])
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", runtime.path())
                .env("XDG_RUNTIME_DIR", runtime.path())
                .env(CHILD, mode);
            match mode {
                "197" => {
                    command.env(INSTALL_GUARD_ENV, "197");
                }
                "198" | "invalid" => {
                    command.env(DAEMON_FENCE_ENV, "198");
                }
                _ => {}
            }
            if let Some(authority) = env::var_os(crate::agent_execution::AUTHORITY_ENV) {
                command.env(crate::agent_execution::AUTHORITY_ENV, authority);
            }
            let output = command.output().unwrap();
            assert!(
                output.status.success(),
                "{mode}: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    fn fence_wait(runtime: &Path, timeout: Duration) -> (io::Result<OwnedLock>, usize) {
        let mut checks = 0;
        let result = shared_launch_fence(runtime, timeout, &mut |_| checks += 1);
        (result, checks)
    }

    #[test]
    fn a_window_waits_out_a_starting_daemon_instead_of_reporting_an_update() {
        let runtime = tempfile::tempdir().unwrap();
        let mut admission = Some(AdmissionFence::acquire_in(runtime.path()).unwrap());
        assert!(matches!(
            fence_holder(runtime.path()).unwrap(),
            FenceHolder::Admission
        ));
        let mut checks = 0;
        let lock = shared_launch_fence(runtime.path(), Duration::from_secs(30), &mut |_| {
            checks += 1;
            // The daemon's listener becomes ready while the window waits.
            admission.take();
        })
        .expect("a finished admission admits the waiting window");
        assert_eq!(checks, 1, "the window waited for the admission once");
        // The window now holds the fence shared, as any starting window does.
        assert!(
            owned_lock(
                &fence_path_in(runtime.path()),
                libc::LOCK_EX | libc::LOCK_NB
            )
            .is_err()
        );
        drop(lock);
    }

    #[test]
    fn an_undeclared_exclusive_holder_is_still_an_update_at_once() {
        let runtime = tempfile::tempdir().unwrap();
        // The reviewed update coordinator, an installer's inherited guard and
        // admissions built before declarations all hold only the fence.
        let update = owned_lock(
            &fence_path_in(runtime.path()),
            libc::LOCK_EX | libc::LOCK_NB,
        )
        .unwrap();
        let (result, checks) = fence_wait(runtime.path(), Duration::from_secs(30));
        let error = result.expect_err("an update refuses the window");
        assert!(is_update_in_progress(&error));
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        assert_eq!(checks, 0, "an update is reported without waiting");
        drop(update);
        assert!(fence_wait(runtime.path(), Duration::ZERO).0.is_ok());
    }

    #[test]
    fn windows_that_check_together_during_an_update_all_report_it() {
        let runtime = tempfile::tempdir().unwrap();
        let _update = owned_lock(
            &fence_path_in(runtime.path()),
            libc::LOCK_EX | libc::LOCK_NB,
        )
        .unwrap();
        // Another starting window is in the middle of its own check, so it
        // holds the declaration this window needs to rule out an admission.
        let mut other_window = Some(
            owned_lock(
                &declaration_path_in(runtime.path()),
                libc::LOCK_EX | libc::LOCK_NB,
            )
            .unwrap(),
        );
        let mut checks = 0;
        let result = shared_launch_fence(runtime.path(), Duration::from_secs(30), &mut |_| {
            checks += 1;
            other_window.take();
        });
        assert!(is_update_in_progress(&result.err().unwrap()));
        assert_eq!(checks, 1, "one more look, not the whole startup wait");
    }

    #[test]
    fn an_update_that_follows_an_admission_is_reported_as_an_update() {
        let runtime = tempfile::tempdir().unwrap();
        let mut admission = Some(AdmissionFence::acquire_in(runtime.path()).unwrap());
        let mut _update = None;
        let mut checks = 0;
        let result = shared_launch_fence(runtime.path(), Duration::from_secs(30), &mut |_| {
            checks += 1;
            // The daemon becomes ready, and an update takes the fence before
            // the waiting window looks again.
            admission.take();
            _update = Some(
                owned_lock(
                    &fence_path_in(runtime.path()),
                    libc::LOCK_EX | libc::LOCK_NB,
                )
                .unwrap(),
            );
        });
        assert!(is_update_in_progress(&result.err().unwrap()));
        assert_eq!(checks, 1);
    }

    #[test]
    fn an_admission_that_outlasts_the_wait_ends_as_a_startup_failure_not_an_update() {
        let runtime = tempfile::tempdir().unwrap();
        let _admission = AdmissionFence::acquire_in(runtime.path()).unwrap();
        let (result, checks) = fence_wait(runtime.path(), Duration::from_millis(120));
        let error = result.err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(!is_update_in_progress(&error));
        assert!(
            error
                .get_ref()
                .is_some_and(|inner| inner.is::<DaemonStillStarting>()),
            "{error}"
        );
        assert!(error.to_string().contains("still starting"), "{error}");
        assert!(checks >= 1);
        // A caller that must not block, such as an opening editor, learns the
        // same thing at once.
        let (result, checks) = fence_wait(runtime.path(), Duration::ZERO);
        let error = result.err().unwrap();
        assert_eq!(checks, 0);
        assert!(!is_update_in_progress(&error));
        assert_eq!(
            error.to_string(),
            "the cagents background service is still starting; try again in a moment, or run `cagents daemon status` to see what it is doing"
        );
    }

    #[test]
    fn a_daemon_that_dies_during_admission_releases_waiting_windows() {
        const HOLDER: &str = "CAGENTS_TEST_DAEMON_ADMISSION_HOLDER";
        if let Some(runtime) = env::var_os(HOLDER) {
            let runtime = PathBuf::from(runtime);
            let _admission = AdmissionFence::acquire_in(&runtime).unwrap();
            fs::write(runtime.join("holder-ready"), b"").unwrap();
            thread::sleep(Duration::from_secs(120));
            return;
        }
        /// A failed assertion must not leave the holder sleeping behind.
        struct Holder(process::Child);
        impl Drop for Holder {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let runtime = tempfile::tempdir().unwrap();
        let mut holder = Holder(
            process::Command::new(env::current_exe().unwrap())
                .args([
                    "--exact",
                    "instance::daemon_admission::tests::a_daemon_that_dies_during_admission_releases_waiting_windows",
                    "--nocapture",
                ])
                .env(HOLDER, runtime.path())
                .stdout(process::Stdio::null())
                .stderr(process::Stdio::null())
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + Duration::from_secs(60);
        while !runtime.path().join("holder-ready").exists() {
            if let Some(status) = holder.0.try_wait().unwrap() {
                panic!("admission holder exited before admitting: {status}");
            }
            assert!(Instant::now() < deadline, "admission holder did not start");
            thread::sleep(Duration::from_millis(10));
        }
        let mut checks = 0;
        let lock = shared_launch_fence(runtime.path(), Duration::from_secs(60), &mut |_| {
            checks += 1;
            if checks == 1 {
                holder.0.kill().unwrap();
                holder.0.wait().unwrap();
            }
        })
        .expect("a dead admission leaves neither a wait nor an update behind");
        assert_eq!(checks, 1);
        drop(lock);
    }

    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "inherited launch fences are verified through /proc/self/fdinfo"
    )]
    fn production_guards_tell_daemon_startup_from_an_update() {
        const CHILD: &str = "CAGENTS_TEST_PRODUCTION_LAUNCH_GUARDS";
        if env::var_os(CHILD).is_none() {
            // The guards locate their runtime through the environment. Give
            // them a private one in a fresh process rather than mutating the
            // shared test runner's environment.
            let root = tempfile::tempdir().unwrap();
            let runtime = root.path().join("runtime");
            fs::create_dir(&runtime).unwrap();
            fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
            let output = process::Command::new(env::current_exe().unwrap())
                .args([
                    "--exact",
                    "instance::daemon_admission::tests::production_guards_tell_daemon_startup_from_an_update",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("XDG_RUNTIME_DIR", &runtime)
                .env("XDG_STATE_HOME", root.path().join("state"))
                .env("XDG_DATA_HOME", root.path().join("data"))
                .env("XDG_CONFIG_HOME", root.path().join("config"))
                .env_remove(DAEMON_FENCE_ENV)
                .env_remove(INSTALL_GUARD_ENV)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "isolated launch guard fixture failed: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            return;
        }
        // A daemon started on its own holds the fence until it is ready.
        let mut daemon = Some(DaemonAdmissionGuard::acquire().unwrap());
        let mut checks = 0;
        let lease = WindowLease::acquire_waiting(false, None, &mut |_| {
            checks += 1;
            daemon.take();
        })
        .expect("a window opened during daemon startup opens once it is ready");
        assert_eq!(checks, 1);
        drop(lease);
        // A daemon admitted under an installer's or recovery launcher's fence
        // is not declared: that owner keeps the fence after the daemon is
        // ready, so a window opened meanwhile reports its update.
        let launcher = owned_lock(&fence_path().unwrap(), libc::LOCK_SH | libc::LOCK_NB).unwrap();
        // SAFETY: this fresh process runs only this test, so it owns FD198
        // and no other thread reads the environment while it changes.
        unsafe {
            assert_eq!(
                libc::dup2(launcher.as_raw_fd(), DAEMON_FENCE_FD),
                DAEMON_FENCE_FD
            );
            env::set_var(DAEMON_FENCE_ENV, DAEMON_FENCE_FD.to_string());
        }
        let daemon = DaemonAdmissionGuard::acquire().unwrap();
        // SAFETY: as above.
        unsafe { env::remove_var(DAEMON_FENCE_ENV) };
        let error = WindowLease::acquire_waiting(false, None, &mut |_| {
            panic!("a window must not wait out an inherited update fence")
        })
        .err()
        .unwrap();
        assert!(is_update_in_progress(&error), "{error}");
        drop(daemon);
        drop(launcher);
        // The reviewed update coordinator holds the same fence for an update.
        let update = UiUpdateGuard::acquire().unwrap();
        let error = WindowLease::acquire_waiting(true, None, &mut |_| {
            panic!("a window must not wait out an update")
        })
        .err()
        .unwrap();
        assert!(is_update_in_progress(&error), "{error}");
        drop(update);

        // Launches that wait together share one startup notice.
        #[cfg(feature = "ui")]
        {
            let sleeper = || process::Command::new("sleep").arg("30").spawn();
            show_startup_wait_notice(sleeper).unwrap();
            show_startup_wait_notice(|| panic!("a second launch shows no second notice")).unwrap();
            dismiss_startup_wait_notice();
            let mut shown = false;
            show_startup_wait_notice(|| {
                shown = true;
                sleeper()
            })
            .unwrap();
            assert!(shown, "a dismissed notice lets the next launch show one");
            dismiss_startup_wait_notice();
        }
    }

    #[test]
    fn a_window_probe_never_refuses_an_admission() {
        let runtime = tempfile::tempdir().unwrap();
        let declaration = declaration_path_in(runtime.path());
        // A starting window checks the fence while holding the declaration.
        let probe = owned_lock(&declaration, libc::LOCK_EX | libc::LOCK_NB).unwrap();
        let release = thread::spawn(move || {
            thread::sleep(Duration::from_millis(20));
            drop(probe);
        });
        let admission = AdmissionFence::acquire_in(runtime.path()).unwrap();
        release.join().unwrap();
        assert!(
            admission.declaration.is_some(),
            "the admission outwaited the probe"
        );
        drop(admission);

        // A probe that never ends costs only the declaration, not the
        // daemon's startup: the admission then reads as an update, as every
        // holder did before declarations.
        let stuck = owned_lock(&declaration, libc::LOCK_EX | libc::LOCK_NB).unwrap();
        let admission = AdmissionFence::acquire_in(runtime.path()).unwrap();
        assert!(admission.declaration.is_none());
        drop(stuck);
        assert!(matches!(
            fence_holder(runtime.path()).unwrap(),
            FenceHolder::Update
        ));
        drop(admission);
        assert!(matches!(
            fence_holder(runtime.path()).unwrap(),
            FenceHolder::Nobody(_)
        ));
    }

    #[test]
    fn a_worktree_check_is_not_an_update() {
        let runtime = tempfile::tempdir().unwrap();
        let fence = fence_path_in(runtime.path());
        let updating = || update_fence_held_in(runtime.path()).unwrap();
        // What new agents wait for.
        #[cfg(feature = "host")]
        let holds_agents = || {
            UpdateFenceRelease::observe(runtime.path())
                .unwrap()
                .is_some()
        };
        assert!(!updating());
        let check = WorktreeFence::acquire_in(runtime.path()).unwrap();
        assert!(!updating());
        #[cfg(feature = "host")]
        assert!(!holds_agents());
        // Starting windows still stay out, and wait rather than give up.
        assert!(matches!(
            fence_holder(runtime.path()).unwrap(),
            FenceHolder::Admission
        ));
        // It says nothing about another runtime directory's fence.
        let elsewhere = tempfile::tempdir().unwrap();
        let _installing = owned_lock(
            &fence_path_in(elsewhere.path()),
            libc::LOCK_EX | libc::LOCK_NB,
        )
        .unwrap();
        assert!(update_fence_held_in(elsewhere.path()).unwrap());
        drop(check);
        assert!(!updating());

        let update = owned_lock(&fence, libc::LOCK_EX | libc::LOCK_NB).unwrap();
        assert!(updating());
        #[cfg(feature = "host")]
        assert!(holds_agents());
        // Neither a refused check nor a starting window's probe hides it.
        assert!(WorktreeFence::acquire_in(runtime.path()).is_err());
        assert!(updating());
        let probe = owned_lock(
            &declaration_path_in(runtime.path()),
            libc::LOCK_EX | libc::LOCK_NB,
        )
        .unwrap();
        assert!(updating());
        drop(probe);
        drop(update);
        assert!(!updating());
    }

    #[test]
    fn concurrent_admissions_share_one_declaration() {
        let runtime = tempfile::tempdir().unwrap();
        let first = AdmissionFence::acquire_in(runtime.path()).unwrap();
        // The fence itself still admits one holder at a time, and a refused
        // admission withdraws its declaration with its error.
        assert_eq!(
            AdmissionFence::acquire_in(runtime.path())
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        drop(first);
        assert!(matches!(
            fence_holder(runtime.path()).unwrap(),
            FenceHolder::Nobody(_)
        ));
        // A declaration alone, as when an admission has declared but not yet
        // taken the fence, never delays a window: the fence is free.
        let _declared = declare_admission(runtime.path()).unwrap();
        assert!(matches!(
            fence_holder(runtime.path()).unwrap(),
            FenceHolder::Nobody(_)
        ));
    }

    #[test]
    fn admission_wait_helper_distinguishes_admissions_windows_and_updates() {
        let runtime = tempfile::tempdir().unwrap();
        let fence = fence_path_in(runtime.path());

        // Declared admission holder (another daemon or worktree removal): wait.
        let admission = AdmissionFence::acquire_in(runtime.path()).unwrap();
        assert!(admission_may_wait_for_fence_in(runtime.path()));
        drop(admission);

        // Undeclared exclusive holder (update or inherited launcher fence): fail immediately.
        let update = owned_lock(&fence, libc::LOCK_EX | libc::LOCK_NB).unwrap();
        assert!(!admission_may_wait_for_fence_in(runtime.path()));
        drop(update);

        // Shared window lock (starting UI window): wait.
        let window = owned_lock(&fence, libc::LOCK_SH | libc::LOCK_NB).unwrap();
        assert_eq!(
            AdmissionFence::acquire_in(runtime.path())
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        assert!(admission_may_wait_for_fence_in(runtime.path()));
        drop(window);

        // Released fence: waitable after a micro-race and immediately acquirable.
        assert!(admission_may_wait_for_fence_in(runtime.path()));
        let acquired = AdmissionFence::acquire_in(runtime.path()).unwrap();
        drop(acquired);

        // Unreadable runtime fails immediately instead of waiting.
        assert!(!admission_may_wait_for_fence_in(
            &runtime.path().join("missing")
        ));
    }
    #[test]
    fn no_open_window_keeps_a_daemon_from_starting() {
        const CHILD: &str = "CAGENTS_TEST_DAEMON_BESIDE_WINDOWS";
        if env::var_os(CHILD).is_none() {
            // Admission locates its runtime through the environment.
            let root = tempfile::tempdir().unwrap();
            let output = process::Command::new(env::current_exe().unwrap())
                .args([
                    "--exact",
                    "instance::daemon_admission::tests::no_open_window_keeps_a_daemon_from_starting",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("XDG_RUNTIME_DIR", root.path())
                .env_remove(DAEMON_FENCE_ENV)
                .env_remove(INSTALL_GUARD_ENV)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            return;
        }
        let runtime = runtime_directory().unwrap();
        let lease = owned_lock(
            &runtime.join(slot_lock_name(PRIMARY_WINDOW)),
            libc::LOCK_EX | libc::LOCK_NB,
        )
        .unwrap();
        let newer = serde_json::to_vec(&WindowCapability {
            format: 1,
            protocol: crate::terminal_ipc::PROTOCOL_VERSION + 1,
            owner: ProcessIdentity::read(process::id()).unwrap(),
        })
        .unwrap();
        // One of another version, one that says nothing of its version and one
        // whose words cannot be read.
        for said in [newer.as_slice(), b"", b"{"] {
            lease.set_len(0).unwrap();
            lease.write_all_at(said, 0).unwrap();
            let admission = DaemonAdmissionGuard::acquire().unwrap();
            assert!(admission._legacy.is_some());
        }
        // One from before window slots holds the application lock itself.
        let legacy = owned_lock(
            &runtime.join(APPLICATION_LOCK_FILE),
            libc::LOCK_EX | libc::LOCK_NB,
        )
        .unwrap();
        assert!(DaemonAdmissionGuard::acquire().unwrap()._legacy.is_none());
        drop((lease, legacy));
        let _update = owned_lock(&fence_path_in(&runtime), libc::LOCK_EX | libc::LOCK_NB).unwrap();
        assert!(
            DaemonAdmissionGuard::acquire().is_err(),
            "an update still keeps it from starting"
        );
    }

    #[test]
    fn borrowed_fence_drop_never_unlocks_its_parent() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("launch");
        let parent = owned_lock(&path, libc::LOCK_SH | libc::LOCK_NB).unwrap();
        let borrowed = LaunchFence::Inherited {
            file: parent.try_clone().unwrap(),
            descriptor: DAEMON_FENCE_FD,
        };
        upgrade_fence(borrowed.file()).unwrap();
        drop(borrowed);
        assert!(
            owned_lock(&path, libc::LOCK_SH | libc::LOCK_NB).is_err(),
            "the parent's description remains exclusive"
        );
        drop(parent);
        assert!(owned_lock(&path, libc::LOCK_EX | libc::LOCK_NB).is_ok());
    }

    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "the fixture reads the lock through /proc/self/fdinfo"
    )]
    fn descriptor_sealing_preserves_only_explicit_forwarded_authority() {
        const CHILD: &str = "CAGENTS_TEST_DAEMON_FENCE_FORWARDING";
        if env::var_os(CHILD).is_none() {
            // Parallel widget/socket fixtures legitimately allocate FD198.
            // Exercise reserved descriptors in a fresh sealed process rather
            // than assuming the shared test runner's descriptor table is empty.
            let mut fixture = process::Command::new(env::current_exe().unwrap());
            fixture
                .args([
                    "--exact",
                    "instance::daemon_admission::tests::descriptor_sealing_preserves_only_explicit_forwarded_authority",
                    "--nocapture",
                ])
                .env(CHILD, "1");
            // SAFETY: the hook only marks inherited descriptors CLOEXEC; no
            // authority from another parallel fixture belongs to this child.
            unsafe {
                fixture.pre_exec(crate::daemon::seal_inherited_descriptors);
            }
            let output = fixture.output().unwrap();
            assert!(
                output.status.success(),
                "isolated fence fixture failed: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("launch");
        let parent = owned_lock(&path, libc::LOCK_SH | libc::LOCK_NB).unwrap();
        let mut command = process::Command::new("/bin/sh");
        command.args(["-c", "cat /proc/self/fdinfo/198"]);
        // SAFETY: the production sealing hook only marks descriptors CLOEXEC.
        unsafe {
            command.pre_exec(crate::daemon::seal_inherited_descriptors);
        }
        forward_fence(&mut command, parent.try_clone().unwrap(), None).unwrap();
        let output = command.output().unwrap();
        assert!(output.status.success());
        let info = String::from_utf8(output.stdout).unwrap();
        assert!(
            info.lines().any(|line| {
                let fields: Vec<_> = line.split_whitespace().collect();
                fields.len() >= 5
                    && fields[0] == "lock:"
                    && fields[2..5] == ["FLOCK", "ADVISORY", "READ"]
            }),
            "{info}"
        );
        drop(command);
        assert!(
            owned_lock(&path, libc::LOCK_EX | libc::LOCK_NB).is_err(),
            "child exit and command drop cannot unlock parent authority"
        );
        // The production refusal is intentional: forwarding must not replace
        // an unrelated descriptor merely because it uses the reserved number.
        use std::os::fd::FromRawFd;
        let unrelated = File::create(root.path().join("unrelated")).unwrap();
        // SAFETY: this sealed fixture owns its descriptor table and FD198 is
        // unused after the forwarded child exited. dup2 creates an owned copy.
        assert_eq!(
            unsafe { libc::dup2(unrelated.as_raw_fd(), DAEMON_FENCE_FD) },
            DAEMON_FENCE_FD,
        );
        // SAFETY: successful dup2 transferred ownership of this new descriptor.
        let reserved = unsafe { File::from_raw_fd(DAEMON_FENCE_FD) };
        let error = forward_fence(
            &mut process::Command::new("true"),
            parent.try_clone().unwrap(),
            None,
        )
        .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EBUSY));
        assert_eq!(
            reserved.metadata().unwrap().ino(),
            unrelated.metadata().unwrap().ino()
        );
    }

    #[test]
    fn failed_upgrade_cannot_be_treated_as_a_retained_shared_fence() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("launch");
        let parent = owned_lock(&path, libc::LOCK_SH | libc::LOCK_NB).unwrap();
        let competing = owned_lock(&path, libc::LOCK_SH | libc::LOCK_NB).unwrap();
        assert!(upgrade_fence(&parent).is_err());
        drop(competing);
        // Linux drops the original shared lock during a failed conversion;
        // Darwin keeps it. Either way startup must stop on the error rather
        // than perform protected writes.
        assert_eq!(
            owned_lock(&path, libc::LOCK_EX | libc::LOCK_NB).is_ok(),
            cfg!(target_os = "linux")
        );
    }
}
