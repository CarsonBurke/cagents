use super::*;

/// Held by an update's worker from the moment the person confirms an update
/// that replaces the daemon until it holds the launch fence. While it is held
/// the daemon starts no new agent work, so the conversations the update waits
/// for drain instead of starting new turns. Agent work it holds stays queued
/// and durable, and starts once the lock is released or the successor daemon
/// takes over. Unlike the launch fence it lets windows open and terminals
/// start. The lock ends with its holder, so a worker that dies releases it.
#[derive(Debug)]
pub struct UpdateDrain {
    _lock: OwnedLock,
}

impl UpdateDrain {
    /// Starts draining, or says why it could not: another worker drains
    /// already, or the runtime directory is unavailable.
    pub fn acquire() -> io::Result<Self> {
        Self::acquire_in(&runtime_directory()?)
    }

    /// [`Self::acquire`] in `runtime`, which tests choose.
    #[doc(hidden)]
    pub fn acquire_in(runtime: &Path) -> io::Result<Self> {
        // A probe asking whether an update drains holds the file shared for
        // a moment; only another drain refuses this one.
        acquire_window_slot(&drain_path_in(runtime), std::thread::sleep)
            .map(|lock| Self { _lock: lock })
    }
}

/// Outside the window slot namespace, which is the lock file name and a dot.
pub(super) fn drain_path_in(runtime: &Path) -> PathBuf {
    runtime.join(format!("{APPLICATION_LOCK_FILE}-update-drain"))
}

/// Whether a confirmed update is draining: see [`UpdateDrain`].
pub fn update_drains() -> bool {
    runtime_directory()
        .and_then(|runtime| update_drains_in(&runtime))
        .unwrap_or(false)
}

pub(crate) fn update_drains_in(runtime: &Path) -> io::Result<bool> {
    let path = drain_path_in(runtime);
    match fs::symlink_metadata(&path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        result => {
            result?;
        }
    }
    exclusive_lock_is_held(&open_owned_lock(&path)?)
}

/// Whether the update's launch fence is held in `runtime`: the update has
/// gone past draining and is saving windows or installing. This process's own
/// check of the windows for a worktree removal is no update.
#[doc(hidden)]
pub fn update_fence_held_in(runtime: &Path) -> io::Result<bool> {
    daemon_admission::probe_foreign_fence(runtime, |fence| {
        exclusive_lock_is_held(&open_owned_lock(fence)?)
    })
    .map(|held| held.unwrap_or(false))
}

/// An open observation of the exact launch fence, or drain, an update
/// already holds.
#[cfg(feature = "host")]
#[doc(hidden)]
pub struct UpdateFenceRelease(File);

#[cfg(feature = "host")]
impl UpdateFenceRelease {
    /// The launch fence, if held, or else the drain lock, if held. Waiting
    /// for the drain to end then wakes its observer, which observes again
    /// and finds the fence when the update went on to take it.
    pub fn observe(runtime: &Path) -> io::Result<Option<Self>> {
        match daemon_admission::probe_foreign_fence(runtime, Self::observe_at)?.flatten() {
            Some(fence) => Ok(Some(fence)),
            None => Self::observe_drain(runtime),
        }
    }

    /// The drain lock alone, if held, for whoever holds the fence itself.
    pub fn observe_drain(runtime: &Path) -> io::Result<Option<Self>> {
        Self::observe_at(&drain_path_in(runtime))
    }

    fn observe_at(path: &Path) -> io::Result<Option<Self>> {
        let file = open_owned_lock(path)?;
        match file.try_lock_shared() {
            Ok(()) => file.unlock().map(|()| None),
            Err(fs::TryLockError::WouldBlock) => {
                let opened = file.metadata()?;
                let named = fs::symlink_metadata(path)?;
                if (opened.dev(), opened.ino()) != (named.dev(), named.ino()) {
                    return Err(io::Error::other("the observed update fence changed"));
                }
                Ok(Some(Self(file)))
            }
            Err(fs::TryLockError::Error(error)) => Err(error),
        }
    }

    pub fn wait(self) -> io::Result<()> {
        owned_file_lock(self.0, libc::LOCK_SH).map(drop)
    }
}

/// Whether the daemon should hold new agent work: an update is draining or
/// past it.
pub fn update_holds_new_work() -> bool {
    update_in_progress() || update_drains()
}

pub fn update_in_progress() -> bool {
    runtime_directory()
        .and_then(|runtime| update_fence_held_in(&runtime))
        .unwrap_or(true)
}

/// A window's own answer that it can't take part in an update now: something
/// open in it would be lost, it couldn't save itself, or it was no longer
/// preparing. Unlike a window that can't be reached or doesn't answer, it
/// goes on working and says why, in `reason`.
#[derive(Debug, thiserror::Error)]
#[error("A window isn't ready. {reason}")]
pub(crate) struct WindowRefusal {
    pub(crate) reason: String,
}

impl WindowRefusal {
    fn error(reason: &str) -> io::Error {
        io::Error::other(Self {
            reason: reason.to_owned(),
        })
    }
}

pub(super) fn update_window(
    runtime: &Path,
    slot: &str,
    action: &str,
    timeout: Duration,
) -> io::Result<()> {
    ask_window(runtime, slot, action, timeout)?
        .map_err(|response| io::Error::other(format!("window {slot}: {response}")))
}

/// What the window in `slot` answers to `action`: `Err` if it refuses, with
/// why.
fn ask_window(
    runtime: &Path,
    slot: &str,
    action: &str,
    timeout: Duration,
) -> io::Result<Result<(), String>> {
    let mut stream = connect_activation_socket(&runtime.join(slot_socket_name(slot)))?;
    stream.set_read_timeout(Some(timeout.max(Duration::from_millis(1))))?;
    stream.set_write_timeout(Some(ACTIVATION_IO_TIMEOUT))?;
    writeln!(stream, "{action}")?;
    let response = read_capped_line(&stream)?;
    Ok(if response == "ok" {
        Ok(())
    } else {
        Err(response)
    })
}

/// How often a window that isn't ready to be saved for an update is asked again.
const WINDOW_READY_POLL: Duration = Duration::from_millis(500);
/// How often one that is just opening is.
const WINDOW_OPENING_POLL: Duration = Duration::from_millis(25);
/// The least time a window has for its first answer, however little of the
/// wait the windows before it left.
const WINDOW_FIRST_ANSWER: Duration = Duration::from_secs(5);

/// Holds a launch fence while a detached updater cooperatively drains windows.
/// No signal is sent to UI processes. Preparation is reversible; a dirty editor
/// or failed durable save cancels the entire update before any commit is sent.
pub struct UiUpdateGuard {
    pub(super) lock: Option<OwnedLock>,
    pub(super) runtime: PathBuf,
    pub(super) _legacy_fence: OwnedLock,
    pub(super) prepared: Vec<String>,
    pub(super) closed: Vec<String>,
    pub(super) close: CloseEvidence,
    pub(super) fallback_executable: Option<PathBuf>,
    pub(super) restore_policy: WindowRestorePolicy,
}

/// A committed window is already closing. After this long its update stops
/// waiting politely: Drop reopens without it, and recovery ends or signals it.
pub(super) const COMMITTED_WINDOW_EXIT_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a saved window that ignored its close deadline has after SIGTERM.
pub(super) const SAVED_WINDOW_TERMINATE_GRACE: Duration = Duration::from_secs(5);
/// SIGKILL cannot be refused; this only bounds the kernel's teardown.
pub(super) const SAVED_WINDOW_KILL_REAP: Duration = Duration::from_secs(5);
/// How often recovery reports a window it is still waiting for.
pub(super) const UNPROVEN_WINDOW_PROGRESS: Duration = Duration::from_secs(15);

/// A lingering window that cannot be proven to have saved since closing.
pub(super) struct Unproven<'a> {
    reason: String,
    /// The pinned process of a window that acknowledged closing and has not
    /// been seen to give up its slot: a daemon cannot start beside it.
    /// None for a window that may be healthy, such as one that never
    /// acknowledged or whose slot another process now holds.
    closing: Option<Closing<'a>>,
}

pub(super) struct Closing<'a> {
    window: &'a VerifiedWindow,
    /// Verified as the slot's current owner, so it may be signalled.
    owns_slot: bool,
}

impl<'a> Unproven<'a> {
    fn unknown(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            closing: None,
        }
    }

    fn closing(reason: String, window: &'a VerifiedWindow, owns_slot: bool) -> Self {
        Self {
            reason,
            closing: Some(Closing { window, owns_slot }),
        }
    }
}

/// What the update can prove about each window it is closing.
#[derive(Default)]
pub(super) struct CloseEvidence {
    /// Window processes pinned when the update prepared them, by slot. A
    /// forced close signals exactly that process, never a reused PID.
    pub(super) pinned: Vec<(String, VerifiedWindow)>,
    /// Slots whose window acknowledged update-commit, with the wall-clock
    /// millisecond at which the commit was requested. Final-flush evidence
    /// recorded before that instant belongs to an earlier save.
    pub(super) committed: Vec<(String, u64)>,
    #[cfg(target_os = "linux")]
    displays: Option<WindowDisplays>,
}

pub(super) fn unix_millis_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

pub(super) fn close_deadline_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        "windows did not finish saving and closing; update cancelled",
    )
}

/// End windows that saved their workspace and acknowledged closing but are
/// still running: SIGTERM to all, one shared grace period, then SIGKILL to
/// any that remain. Every step is logged to the update job.
pub(super) fn end_saved_windows(
    windows: &[(&str, &VerifiedWindow)],
    waited: Duration,
    grace: Duration,
) -> io::Result<()> {
    let signal = |slot: &str, window: &VerifiedWindow, signal, name| {
        window.signal(signal).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!(
                    "could not send {name} to window {slot} (pid {}): {error}",
                    window.pid
                ),
            )
        })
    };
    let mut running = Vec::with_capacity(windows.len());
    for &(slot, window) in windows {
        let pid = window.pid;
        if signal(slot, window, libc::SIGTERM, "SIGTERM")? {
            eprintln!(
                "Window {slot} (pid {pid}) saved its layout and acknowledged closing, but is still running after {}s; sent SIGTERM.",
                waited.as_secs()
            );
            running.push((slot, window));
        } else {
            eprintln!(
                "Window {slot} (pid {pid}) exited on its own after {}s.",
                waited.as_secs()
            );
        }
    }
    let deadline = std::time::Instant::now() + grace;
    let mut killed = Vec::new();
    for (slot, window) in running {
        let pid = window.pid;
        if window.wait_exit(deadline.saturating_duration_since(std::time::Instant::now()))? {
            eprintln!("Window {slot} (pid {pid}) exited after SIGTERM.");
            continue;
        }
        if signal(slot, window, libc::SIGKILL, "SIGKILL")? {
            eprintln!(
                "Window {slot} (pid {pid}) did not exit within {}s of SIGTERM; sent SIGKILL.",
                grace.as_secs()
            );
            killed.push((slot, window));
        } else {
            eprintln!("Window {slot} (pid {pid}) exited after SIGTERM.");
        }
    }
    let deadline = std::time::Instant::now() + SAVED_WINDOW_KILL_REAP;
    for (slot, window) in killed {
        let pid = window.pid;
        if !window.wait_exit(deadline.saturating_duration_since(std::time::Instant::now()))? {
            return Err(io::Error::other(format!(
                "window {slot} (pid {pid}) did not exit after SIGKILL"
            )));
        }
        eprintln!("Window {slot} (pid {pid}) exited after SIGKILL.");
    }
    Ok(())
}

#[derive(Debug)]
pub(super) enum RestoredWindow {
    Ready(Option<String>),
    #[cfg(target_os = "linux")]
    AvailableWithRecoveryNotice(String),
    // macOS activation can prove the window opened. Only its launch reply
    // carries pane notes.
    #[cfg(target_os = "macos")]
    Opened,
    Reconnecting {
        device: String,
        note: Option<String>,
    },
}

#[derive(Debug, Default)]
pub(crate) struct WindowRestoreOutcomes {
    pub(super) by_slot: BTreeMap<String, io::Result<RestoredWindow>>,
    pub(super) failed_lease_check: bool,
}

impl WindowRestoreOutcomes {
    pub(super) fn notes(self, slots: &[String], verifying: bool) -> io::Result<Option<String>> {
        let mut by_slot = self.by_slot;
        let attempted = by_slot.len();
        let mut device_windows: BTreeMap<String, (usize, usize)> = BTreeMap::new();
        for result in slots.iter().filter_map(|slot| by_slot.get(slot)) {
            if let Ok(RestoredWindow::Reconnecting { device, .. }) = result {
                let (count, _) = device_windows.entry(device.clone()).or_default();
                *count += 1;
            }
        }
        let mut errors = Vec::new();
        let mut notes = Vec::new();
        for slot in slots {
            match by_slot.remove(slot) {
                Some(Ok(RestoredWindow::Ready(Some(note)))) => notes.push((slot.clone(), note)),
                #[cfg(target_os = "linux")]
                Some(Ok(RestoredWindow::AvailableWithRecoveryNotice(note))) => {
                    notes.push((slot.clone(), note));
                }
                Some(Ok(RestoredWindow::Reconnecting { device, note })) => {
                    let (count, ordinal) = device_windows.entry(device.clone()).or_default();
                    *ordinal += 1;
                    if let Some(note) = note {
                        let label = if *count > 1 {
                            format!("window {ordinal} on {device}")
                        } else {
                            format!("the window on {device}")
                        };
                        notes.push((label, note));
                    }
                }
                Some(Err(error)) if verifying && slots.len() == 1 => return Err(error),
                Some(Err(error)) => errors.push((slot.as_str(), error.to_string())),
                _ => {}
            }
        }
        let notes = (!notes.is_empty()).then(|| window_failures(&notes, Some(attempted)));
        if errors.is_empty() {
            return Ok(notes);
        }
        let common = (!verifying && !self.failed_lease_check).then_some(attempted);
        let mut failure = window_failures(&errors, common);
        if let Some(notes) = notes {
            failure.push('\n');
            failure.push_str(&notes);
        }
        Err(io::Error::other(failure))
    }
}

/// The authenticated reply supersedes earlier evidence for the same slot.
/// Reconnect screens have no activation reply, so keep that slot's launch note.
/// A failed verification keeps the earlier note as part of the failure.
pub(crate) fn verified_window_restore_notes(
    slots: &[String],
    launched: io::Result<WindowRestoreOutcomes>,
    verified: io::Result<WindowRestoreOutcomes>,
) -> io::Result<Option<String>> {
    let (launched, launch_error) = match launched {
        Ok(outcomes) => (outcomes, None),
        Err(error) => (WindowRestoreOutcomes::default(), Some(error)),
    };
    let include_launch_error = |verify: io::Error| match &launch_error {
        None => verify,
        Some(launch) => io::Error::new(
            verify.kind(),
            format!("{launch}. The verification retry reported {verify}"),
        ),
    };
    let mut verified = match verified {
        Ok(verified) => verified,
        Err(verify) => {
            let verify = include_launch_error(verify);
            let launch_report = match launched.notes(slots, false) {
                Ok(None) => return Err(verify),
                Ok(Some(notes)) => notes,
                Err(launch) => launch.to_string(),
            };
            return Err(io::Error::new(
                verify.kind(),
                format!("{verify}\n{launch_report}"),
            ));
        }
    };
    for (slot, earlier) in launched.by_slot {
        match (earlier, verified.by_slot.get_mut(&slot)) {
            (
                Ok(RestoredWindow::Reconnecting { device, note }),
                Some(Ok(RestoredWindow::Reconnecting {
                    device: confirmed,
                    note: current,
                })),
            ) if device == *confirmed && current.is_none() => *current = note,
            #[cfg(target_os = "macos")]
            (
                Ok(earlier @ RestoredWindow::Ready(_)),
                Some(Ok(current @ RestoredWindow::Opened)),
            ) => {
                *current = earlier;
            }
            (Err(launch), Some(Err(verify))) if launch.to_string() != verify.to_string() => {
                *verify = io::Error::new(
                    verify.kind(),
                    format!("{launch}. The verification retry reported {verify}"),
                );
            }
            (
                Ok(
                    RestoredWindow::Ready(Some(note))
                    | RestoredWindow::Reconnecting {
                        note: Some(note), ..
                    },
                ),
                Some(Err(verify)),
            ) => {
                *verify = io::Error::new(
                    verify.kind(),
                    format!("{verify}. The window reported this before verification: {note}"),
                );
            }
            _ => {}
        }
    }
    verified.notes(slots, true).map_err(include_launch_error)
}

impl UiUpdateGuard {
    /// Retain this exact exclusive fence through an authenticated recovery.
    /// A plain File duplicate closes without explicitly unlocking its parent.
    pub(crate) fn duplicate_for_recovery(&self) -> io::Result<(File, File)> {
        let fence = self
            .lock
            .as_ref()
            .ok_or_else(|| io::Error::other("update launch fence was released"))?
            .try_clone()?;
        Ok((fence, self._legacy_fence.try_clone()?))
    }

    /// Exact slots frozen by this update, for an explicitly authorized recovery.
    pub(crate) fn prepared_window_slots(&self) -> &[String] {
        &self.prepared
    }

    /// The authenticated windows while this guard is held. Its shared legacy
    /// fence already excludes a legacy exclusive UI owner, so absence of
    /// window leases means no windows; probing legacy exclusivity again would
    /// conflict with the guard's own fence.
    pub(crate) fn verified_windows(&self) -> io::Result<Vec<VerifiedWindow>> {
        verified_window_lease_owners_in(&self.runtime, Path::new("/proc"))
    }

    pub fn set_fallback_executable(&mut self, executable: PathBuf) {
        self.fallback_executable = Some(executable);
    }

    /// Apply to every later launch, including Drop after a partial close.
    pub(crate) fn set_recovery_restore_only(&mut self) {
        self.restore_policy = WindowRestorePolicy::ExistingOnly;
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn restore_policy(&self) -> WindowRestorePolicy {
        self.restore_policy
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn set_restore_policy(&mut self, policy: WindowRestorePolicy) {
        self.restore_policy = policy;
    }

    /// An exact successor may still be restoring and holds its own copy of
    /// the launch fence. Close this copy without unlocking that description.
    #[cfg_attr(
        target_os = "macos",
        allow(dead_code, reason = "Darwin updater wiring is separate")
    )]
    pub(crate) fn leave_launch_fence_with_successor(&mut self) {
        if let Some(lock) = self.lock.take() {
            drop(lock.into_file());
        }
    }

    /// An already committed close is recorded in the retained checkpoint.
    /// Leave those windows there when no launch can yet reach the successor.
    pub(crate) fn defer_reopening_to_recovery(&mut self) {
        self.closed.clear();
    }

    pub(crate) fn running_window_slots(&self) -> io::Result<Vec<String>> {
        running_window_slots(&self.runtime)
    }

    pub fn has_running_windows(&self) -> io::Result<bool> {
        self.running_window_slots().map(|slots| !slots.is_empty())
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn capture_window_displays(&mut self) -> io::Result<()> {
        let mut slots = BTreeMap::new();
        let owners = self.verified_windows()?;
        for slot in self.running_window_slots()? {
            let result = (|| {
                let lease = self.runtime.join(slot_lock_name(&slot));
                let owner = owners
                    .iter()
                    .find(|owner| owner.lease_path == lease)
                    .ok_or_else(|| io::Error::other("The window lease owner could not be verified"))?;
                let changed = || io::Error::other("The window changed its lease owner");
                if !owner.still_owns_lease()? {
                    return Err(changed());
                }
                let process = Path::new("/proc").join(owner.pid.to_string());
                let display = WindowDisplay::read(&process)?;
                if !owner.still_owns_lease()? {
                    return Err(changed());
                }
                Ok(display)
            })()
            .map_err(|error| {
                io::Error::other(format!(
                    "Could not identify the desktop for window {slot}. {error}. Existing windows are still open."
                ))
            })?;
            slots.insert(slot, result);
        }
        self.close.displays = if slots.is_empty() {
            None
        } else {
            Some(WindowDisplays {
                boot: crate::model::current_boot_id()?,
                slots,
            })
        };
        Ok(())
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn window_displays(&self) -> Option<&WindowDisplays> {
        self.close.displays.as_ref()
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn set_window_displays(
        &mut self,
        displays: Option<WindowDisplays>,
    ) -> io::Result<()> {
        if let Some(displays) = displays
            && displays.boot == crate::model::current_boot_id()?
        {
            self.close.displays = Some(displays);
        }
        Ok(())
    }

    /// Pass the held launch fence to an installer that would otherwise try to
    /// acquire it again. The child validates both this exact lock description
    /// and the completed window shutdown; an environment flag is not authority.
    pub fn inherit_for_install(&self, command: &mut process::Command) -> io::Result<()> {
        use std::os::unix::process::CommandExt;
        let lock = self
            .lock
            .as_ref()
            .ok_or_else(|| io::Error::other("update launch fence was released"))?;
        let fd = lock.as_raw_fd();
        command.env(INSTALL_GUARD_ENV, INSTALL_GUARD_FD.to_string());
        // SAFETY: the guard remains alive through spawn. Only descriptor
        // syscalls execute after fork, and the reserved slot cannot overwrite
        // another inherited release asset.
        unsafe {
            command.pre_exec(move || {
                if fd != INSTALL_GUARD_FD {
                    if libc::fcntl(INSTALL_GUARD_FD, libc::F_GETFD) != -1 {
                        return Err(io::Error::from_raw_os_error(libc::EBUSY));
                    }
                    if libc::dup2(fd, INSTALL_GUARD_FD) == -1 {
                        return Err(io::Error::last_os_error());
                    }
                }
                if libc::fcntl(INSTALL_GUARD_FD, libc::F_SETFD, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Ok(())
    }

    pub fn acquire() -> io::Result<Self> {
        Self::acquire_with_operation(libc::LOCK_EX | libc::LOCK_NB)
    }

    /// Acquire the UI update launch fence, retrying briefly on contention while
    /// a previous update worker or window launch finishes tearing down.
    pub fn acquire_waiting(timeout: Duration) -> io::Result<Self> {
        let deadline = Instant::now() + timeout;
        loop {
            match Self::acquire() {
                Ok(guard) => return Ok(guard),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(error);
                    }
                    std::thread::sleep(remaining.min(Duration::from_millis(50)));
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Takes over the launch fence this process inherited, to finish an update
    /// that the process holding the other copy began. That one waits for this
    /// process and doesn't use its copy again.
    #[cfg(target_os = "linux")]
    pub(crate) fn from_inherited(timeout: Duration) -> io::Result<Self> {
        use std::os::fd::FromRawFd;

        let deadline = Instant::now() + timeout;
        // An earlier attempt may have released the fence to reopen windows
        // before it ended. Locking a description that holds the lock is free.
        // SAFETY: flock takes scalar values; a missing descriptor is EBADF.
        while unsafe { libc::flock(INSTALL_GUARD_FD, libc::LOCK_EX | libc::LOCK_NB) } == -1 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::WouldBlock || Instant::now() >= deadline {
                return Err(error);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        validate_install_fence(false)?;
        let mut guard = Self::acquire_legacy(runtime_directory()?)?;
        // SAFETY: the validated descriptor is this process's own copy, and
        // nothing else here owns it.
        guard.lock = Some(unsafe {
            if libc::fcntl(INSTALL_GUARD_FD, libc::F_SETFD, libc::FD_CLOEXEC) == -1 {
                return Err(io::Error::last_os_error());
            }
            OwnedLock::held(File::from_raw_fd(INSTALL_GUARD_FD))
        });
        Ok(guard)
    }

    /// Lets go of the launch fence for `work`, which changes nothing that is in
    /// use, and takes it back. Windows open and agents start meanwhile, so what
    /// was seen under the fence before has to be looked at again. Why `work`
    /// failed comes before why the fence couldn't be had again.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn while_free<T, E: From<io::Error>>(
        &self,
        timeout: Duration,
        work: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E> {
        let lock = self
            .lock
            .as_ref()
            .ok_or_else(|| io::Error::other("update launch fence was released"))?;
        lock.unlock()?;
        let done = work();
        let deadline = Instant::now() + timeout;
        let taken_back = loop {
            match lock.try_lock() {
                Ok(()) => break Ok(()),
                Err(fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(fs::TryLockError::WouldBlock) => {
                    break Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "cagents is starting or being installed elsewhere; try again in a moment",
                    ));
                }
                Err(fs::TryLockError::Error(error)) => break Err(error),
            }
        };
        let done = done?;
        taken_back?;
        Ok(done)
    }

    /// Wait on a fresh description for the installer or successor to release
    /// its inherited launch fence. A timed-out waiter owns no queued flock.
    #[cfg(target_os = "linux")]
    pub(crate) fn acquire_after_updater(timeout: Duration) -> io::Result<Self> {
        let runtime = runtime_directory()?;
        let lock = Self::wait_for_launch_fence(&runtime, timeout)?;
        let mut guard = Self::acquire_legacy(runtime)?;
        guard.lock = Some(lock);
        Ok(guard)
    }

    /// Leave the successor's inherited description locked, then wait under
    /// the ordinary window admission contract. The caller reports errors
    /// explicitly, so an early return must never launch windows from Drop.
    #[cfg(target_os = "linux")]
    pub(crate) fn wait_after_successor(
        mut self,
        timeout: Duration,
    ) -> io::Result<(Self, Vec<String>)> {
        self.leave_launch_fence_with_successor();
        let mut slots = std::mem::take(&mut self.closed);
        self.lock = Some(Self::wait_for_launch_fence(&self.runtime, timeout)?);
        for slot in self.prepared.drain(..) {
            if update_window(
                &self.runtime,
                &slot,
                "update-cancel",
                Duration::from_secs(2),
            )
            .is_ok()
            {
                slots.retain(|closed| closed != &slot);
            }
        }
        Ok((self, slots))
    }

    #[cfg(target_os = "linux")]
    fn wait_for_launch_fence(runtime: &Path, timeout: Duration) -> io::Result<OwnedLock> {
        let deadline = Instant::now() + timeout;
        let path = daemon_admission::fence_path_in(runtime);
        let lock = open_owned_lock(&path)?;
        loop {
            match lock.try_lock() {
                Ok(()) => {
                    let opened = lock.metadata()?;
                    let current = fs::symlink_metadata(&path)?;
                    if opened.dev() != current.dev() || opened.ino() != current.ino() {
                        return Err(io::Error::other("the update launch fence changed"));
                    }
                    return Ok(OwnedLock::held(lock));
                }
                Err(fs::TryLockError::WouldBlock) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "the update did not release its window launch fence",
                        ));
                    }
                    std::thread::sleep(remaining.min(Duration::from_millis(25)));
                }
                Err(fs::TryLockError::Error(error)) => return Err(error),
            }
        }
    }

    /// Let a window that is already taking its slot reach the fence naturally.
    /// The detached flock waiter owns no update lease if this budget expires.
    pub(crate) fn acquire_for_cutover() -> io::Result<Self> {
        match Self::acquire() {
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => (),
            result => return result,
        }
        let (send, receive) = std::sync::mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("cutover-launch-fence".into())
            .spawn(move || {
                let _ = send.send(Self::acquire_with_operation(libc::LOCK_EX));
            })?;
        receive
            .recv_timeout(CUTOVER_READY_TIMEOUT)
            .map_err(|error| {
                io::Error::other(format!(
                    "The saved window launch fence was unavailable: {error}"
                ))
            })?
    }

    fn acquire_with_operation(operation: libc::c_int) -> io::Result<Self> {
        let runtime = runtime_directory()?;
        let lock = owned_lock(
            &runtime.join(format!("{APPLICATION_LOCK_FILE}.update")),
            operation,
        )
        .map_err(|error| {
            if error.kind() == io::ErrorKind::WouldBlock {
                io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "another update or window launch is in progress; try again in a moment",
                )
            } else {
                error
            }
        })?;
        let mut guard = Self::acquire_legacy(runtime)?;
        guard.lock = Some(lock);
        Ok(guard)
    }

    fn acquire_legacy(runtime: PathBuf) -> io::Result<Self> {
        let legacy = owned_lock(
            &runtime.join(APPLICATION_LOCK_FILE),
            libc::LOCK_SH | libc::LOCK_NB,
        )
        .map_err(|error| {
            io::Error::new(
                error.kind(),
                "an older UI is running; close it before updating",
            )
        })?;
        Ok(Self {
            lock: None,
            _legacy_fence: legacy,
            runtime,
            prepared: Vec::new(),
            closed: Vec::new(),
            close: CloseEvidence::default(),
            fallback_executable: None,
            restore_policy: WindowRestorePolicy::Ordinary,
        })
    }

    pub fn prepare_and_close_windows(&mut self, timeout: Duration) -> io::Result<Vec<String>> {
        self.prepare_and_close_windows_with_preflight(timeout, |_| Ok(()))
    }

    /// Check flushed saved panes before committing any source window to close.
    pub(crate) fn prepare_and_close_windows_with_preflight(
        &mut self,
        timeout: Duration,
        preflight: impl FnOnce(&Self) -> io::Result<()>,
    ) -> io::Result<Vec<String>> {
        let slots = self.prepare_windows(timeout)?;
        preflight(self)?;
        self.close_prepared_windows(&slots, timeout)?;
        Ok(slots)
    }

    /// Flush and freeze windows while a candidate asks for destructive consent.
    /// Dropping the guard cancels preparation without closing a window.
    pub(crate) fn prepare_windows(&mut self, timeout: Duration) -> io::Result<Vec<String>> {
        self.prepare_windows_waiting(timeout, |reason| Err(WindowRefusal::error(reason)))
    }

    /// [`Self::prepare_windows`], which asks a window that isn't ready, as
    /// while a dialog is open in it, again until `timeout`. `waits` hears why
    /// it isn't each time, and may end the wait. Each window has at least
    /// [`WINDOW_FIRST_ANSWER`] for its first answer, so the wait can outlast
    /// `timeout` by that much per window.
    pub(crate) fn prepare_windows_waiting<E: From<io::Error>>(
        &mut self,
        timeout: Duration,
        mut waits: impl FnMut(&str) -> Result<(), E>,
    ) -> Result<Vec<String>, E> {
        let deadline = std::time::Instant::now() + timeout;
        let slots = running_window_slots(&self.runtime)?;
        #[cfg(target_os = "linux")]
        if self
            .close
            .displays
            .as_ref()
            .is_some_and(|displays| slots.iter().any(|slot| !displays.slots.contains_key(slot)))
        {
            return Err(io::Error::other(
                "The windows changed after the desktop check. Existing windows are still open.",
            )
            .into());
        }
        let mut ready = Vec::with_capacity(slots.len());
        for slot in slots {
            self.prepared.push(slot.clone());
            let mut refused: Option<String> = None;
            let listens_by = std::time::Instant::now() + WINDOW_FIRST_ANSWER;
            loop {
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                let patience = if refused.is_none() {
                    left.max(WINDOW_FIRST_ANSWER)
                } else {
                    left
                };
                let asked = ask_window(&self.runtime, &slot, "update-prepare", patience);
                let failed = match asked {
                    Ok(Ok(())) => {
                        ready.push(slot);
                        break;
                    }
                    Ok(Err(response)) => {
                        let reason = response.strip_prefix("error: ").unwrap_or(&response);
                        waits(reason)?;
                        refused = Some(reason.to_owned());
                        WindowRefusal::error(reason)
                    }
                    // Waited for, it may have been closed instead.
                    Err(_)
                        if refused.is_some()
                            && !running_window_slots(&self.runtime)?.contains(&slot) =>
                    {
                        self.prepared.pop();
                        break;
                    }
                    // One that is opening has its slot before it listens.
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                        ) && std::time::Instant::now() < listens_by =>
                    {
                        if !running_window_slots(&self.runtime)?.contains(&slot) {
                            self.prepared.pop();
                            break;
                        }
                        std::thread::sleep(WINDOW_OPENING_POLL);
                        continue;
                    }
                    Err(error) => match &refused {
                        // Out of time, what it last said is still why.
                        Some(reason)
                            if matches!(
                                error.kind(),
                                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                            ) =>
                        {
                            WindowRefusal::error(reason)
                        }
                        _ => error,
                    },
                };
                if refused.is_none() || std::time::Instant::now() + WINDOW_READY_POLL >= deadline {
                    return Err(failed.into());
                }
                std::thread::sleep(WINDOW_READY_POLL);
            }
        }
        let slots = ready;
        // Pin each prepared process now, while its identity is reviewed. A
        // window that cannot be pinned is never forced closed later.
        match verified_window_lease_owners_in(&self.runtime, Path::new("/proc")) {
            Ok(windows) => {
                self.close.pinned = windows
                    .into_iter()
                    .filter_map(|window| {
                        let slot = slots.iter().find(|slot| {
                            window.lease_path == self.runtime.join(slot_lock_name(slot))
                        })?;
                        Some((slot.clone(), window))
                    })
                    .collect();
            }
            Err(error) => eprintln!(
                "Could not identify the prepared window processes: {error}. A window that does not close in time cancels the update."
            ),
        }
        Ok(slots)
    }

    /// Finish draining the windows this update prepared, if any.
    pub(crate) fn close_remaining_prepared_windows(
        &mut self,
        timeout: Duration,
    ) -> io::Result<bool> {
        if self.prepared.is_empty() {
            return Ok(false);
        }
        let slots = self.prepared.clone();
        self.close_prepared_windows(&slots, timeout)?;
        Ok(true)
    }

    /// Human review has no window-RPC deadline. Closing gets its own budget.
    pub(crate) fn close_prepared_windows(
        &mut self,
        slots: &[String],
        timeout: Duration,
    ) -> io::Result<()> {
        self.close_prepared_windows_with(
            slots,
            timeout,
            crate::diagnostics::ui_final_flush_complete,
            SAVED_WINDOW_TERMINATE_GRACE,
        )
    }

    pub(super) fn close_prepared_windows_with(
        &mut self,
        slots: &[String],
        timeout: Duration,
        flushed: impl Fn(u32, u64) -> io::Result<bool>,
        grace: Duration,
    ) -> io::Result<()> {
        let deadline = std::time::Instant::now() + timeout;
        for slot in slots {
            // A lost ACK cannot prove that the UI did not accept an irreversible close.
            self.closed.push(slot.clone());
            let requested = unix_millis_now();
            update_window(
                &self.runtime,
                slot,
                "update-commit",
                deadline.saturating_duration_since(std::time::Instant::now()),
            )?;
            self.close.committed.push((slot.clone(), requested));
        }
        while !running_window_slots(&self.runtime)?.is_empty() {
            if std::time::Instant::now() >= deadline {
                self.terminate_saved_windows(timeout, &flushed, grace)?;
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        self.prepared.clear();
        Ok(())
    }

    /// At the close deadline, end windows that already saved but did not
    /// exit. Each must have acknowledged update-commit and then recorded a
    /// complete final flush; nothing it owns remains unsaved. Any other
    /// lingering window cancels the update, and every window keeps running.
    pub(super) fn terminate_saved_windows(
        &self,
        waited: Duration,
        flushed: &impl Fn(u32, u64) -> io::Result<bool>,
        grace: Duration,
    ) -> io::Result<()> {
        let lingering = running_window_slots(&self.runtime)?;
        let mut saved = Vec::with_capacity(lingering.len());
        for slot in &lingering {
            match self.saved_window(slot, flushed) {
                Ok(Some(window)) => saved.push((slot.as_str(), window)),
                Ok(None) => eprintln!("Window {slot} exited at the close deadline."),
                Err(Unproven { reason, .. }) => {
                    eprintln!(
                        "Window {slot} is still open after {}s and {reason}; it keeps running.",
                        waited.as_secs()
                    );
                    return Err(close_deadline_error());
                }
            }
        }
        end_saved_windows(&saved, waited, grace)?;
        let remaining = running_window_slots(&self.runtime)?;
        if !remaining.is_empty() {
            eprintln!(
                "Window {} still holds a slot after the saved windows exited.",
                remaining.join(", ")
            );
            return Err(close_deadline_error());
        }
        eprintln!("Every window closed; continuing the update.");
        Ok(())
    }

    /// The pinned window for `slot` if it is proven to have nothing unsaved,
    /// or None if that process has already exited and released its slot.
    pub(super) fn saved_window(
        &self,
        slot: &str,
        flushed: &impl Fn(u32, u64) -> io::Result<bool>,
    ) -> Result<Option<&VerifiedWindow>, Unproven<'_>> {
        let Some((_, window)) = self.close.pinned.iter().find(|(s, _)| s == slot) else {
            return Err(Unproven::unknown(
                "its process was not identified when the update prepared it",
            ));
        };
        // An exit between listing slots and verifying the process is success,
        // not an unverifiable window: its procfs entries are already gone.
        let exited = |window: &VerifiedWindow| !window.is_alive();
        if exited(window) {
            return Ok(None);
        }
        let Some((_, requested)) = self.close.committed.iter().find(|(s, _)| s == slot) else {
            return Err(Unproven::unknown("did not acknowledge closing"));
        };
        match window.still_owns_lease() {
            Ok(true) => {}
            _ if exited(window) => return Ok(None),
            Ok(false) => {
                return Err(Unproven::unknown(
                    "its slot now belongs to a different process",
                ));
            }
            Err(error) => {
                return Err(Unproven::closing(
                    format!("its process could not be verified: {error}"),
                    window,
                    false,
                ));
            }
        }
        match flushed(window.pid, *requested) {
            Ok(true) => Ok(Some(window)),
            Ok(false) => Err(Unproven::closing(
                "has not reported that its layout was saved".into(),
                window,
                true,
            )),
            Err(error) => Err(Unproven::closing(
                format!("its save report could not be read: {error}"),
                window,
                true,
            )),
        }
    }

    /// Before a daemon restarts after rollback, ensure no committed window
    /// still holds its slot. A daemon admits only authenticated live windows,
    /// and a half-exited one fails that check: a daemon restarted beside it
    /// exits instead of serving. Wait for committed windows, then end those
    /// that already saved. Any other window that acknowledged closing and
    /// still holds its slot gets one SIGTERM and is waited for without a cap,
    /// since starting beside it cannot succeed; only interrupting this worker
    /// ends that wait, with Interrupted. Windows that never acknowledged, or
    /// whose slot another process now holds, may be healthy live windows the
    /// daemon admits: they are left alone and the restart proceeds.
    pub(crate) fn settle_committed_windows(&self) -> io::Result<()> {
        // Only a signal to this worker ends the wait: a daemon started beside
        // a window that holds its slot can only be refused.
        let _interrupt = crate::update::WorkerInterrupt::install()?;
        self.settle_committed_windows_with(
            COMMITTED_WINDOW_EXIT_TIMEOUT,
            crate::diagnostics::ui_final_flush_complete,
            SAVED_WINDOW_TERMINATE_GRACE,
            crate::update::WorkerInterrupt::requested,
            UNPROVEN_WINDOW_PROGRESS,
        )
    }

    pub(super) fn settle_committed_windows_with(
        &self,
        timeout: Duration,
        flushed: impl Fn(u32, u64) -> io::Result<bool>,
        grace: Duration,
        interrupted: impl Fn() -> bool,
        progress: Duration,
    ) -> io::Result<()> {
        match self.wait_for_committed_windows_within(timeout) {
            Err(error) if error.kind() == io::ErrorKind::TimedOut => {}
            settled => return settled,
        }
        let live = running_window_slots(&self.runtime)?;
        let mut unsaved = Vec::new();
        let mut saved = Vec::new();
        for slot in self.closed.iter().filter(|slot| live.contains(slot)) {
            match self.saved_window(slot, &flushed) {
                Ok(Some(window)) => saved.push((slot.as_str(), window)),
                Ok(None) => {}
                Err(Unproven {
                    reason,
                    closing: Some(closing),
                }) => {
                    eprintln!(
                        "Window {slot} is still closing after {}s and {reason}.",
                        timeout.as_secs()
                    );
                    unsaved.push((slot.as_str(), closing));
                }
                Err(Unproven {
                    reason,
                    closing: None,
                }) => eprintln!(
                    "Window {slot} is still open after {}s and {reason}; it keeps running beside the restarted background service.",
                    timeout.as_secs()
                ),
            }
        }
        end_saved_windows(&saved, timeout, grace)?;
        // It saved when it acknowledged closing; SIGTERM lets it exit cleanly.
        // Without a later save report it is never killed.
        for (slot, Closing { window, owns_slot }) in &unsaved {
            if !owns_slot {
                continue;
            }
            match window.signal(libc::SIGTERM) {
                Ok(true) => eprintln!("Window {slot} (pid {}): sent SIGTERM.", window.pid),
                Ok(false) => {}
                Err(error) => eprintln!(
                    "Could not send SIGTERM to window {slot} (pid {}): {error}",
                    window.pid
                ),
            }
        }
        let mut next_progress = std::time::Instant::now();
        loop {
            let live = running_window_slots(&self.runtime)?;
            // Once its pinned process is gone, whatever holds the slot is a
            // different window that the restarted daemon can admit.
            let waiting: Vec<_> = unsaved
                .iter()
                .filter(|(slot, closing)| {
                    closing.window.is_alive() && live.iter().any(|live| live == slot)
                })
                .map(|(slot, closing)| (*slot, closing.owns_slot.then_some(closing.window.pid)))
                .collect();
            if waiting.is_empty() {
                return Ok(());
            }
            if interrupted() {
                let reports: Vec<_> = waiting
                    .iter()
                    .map(|(slot, pid)| match pid {
                        Some(pid) => format!(
                            "Window {slot} (pid {pid}) is still closing, so the background service was not restarted. To continue now, end it: kill {pid}, then run: cagents daemon start"
                        ),
                        None => format!(
                            "Window {slot} is still closing, so the background service was not restarted. Once it exits, run: cagents daemon start"
                        ),
                    })
                    .collect();
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    reports.join(" "),
                ));
            }
            if std::time::Instant::now() >= next_progress {
                for (slot, pid) in &waiting {
                    match pid {
                        Some(pid) => eprintln!(
                            "Window {slot} (pid {pid}) is still closing; the background service restarts as soon as it exits. To continue now, end it: kill {pid}"
                        ),
                        None => eprintln!(
                            "Window {slot} is still closing; the background service restarts as soon as it exits."
                        ),
                    }
                }
                next_progress = std::time::Instant::now() + progress;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    pub(super) fn wait_for_committed_windows_within(&self, timeout: Duration) -> io::Result<()> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let live = running_window_slots(&self.runtime)?;
            let lingering: Vec<_> = self
                .closed
                .iter()
                .filter(|slot| live.contains(slot))
                .map(String::as_str)
                .collect();
            if lingering.is_empty() {
                return Ok(());
            }
            if std::time::Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "window {} is still closing after {}s",
                        lingering.join(", "),
                        timeout.as_secs()
                    ),
                ));
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    /// The windows [`Self::relaunch_closed_windows`] reopens itself: every
    /// closed one, unless some prepared window never closed, in which case
    /// Drop reopens them instead.
    pub(crate) fn reopened_slots(&self) -> Vec<String> {
        if self.prepared.is_empty() {
            self.closed.clone()
        } else {
            Vec::new()
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn has_closed_windows(&self) -> bool {
        !self.closed.is_empty()
    }

    /// Finish a staged update without reopening windows that never closed.
    /// On a partial close, Drop cancels the remaining prepared windows and waits
    /// for committed windows to exit before reopening only those slots.
    pub(crate) fn relaunch_closed_windows(
        mut self,
        executable: &Path,
    ) -> io::Result<Option<String>> {
        if self.prepared.is_empty() {
            let closed = self.closed.clone();
            self.relaunch_windows_with_notes(&closed, executable)
        } else {
            self.set_fallback_executable(executable.to_owned());
            drop(self);
            Ok(None)
        }
    }

    pub fn relaunch_windows(self, slots: &[String], executable: &Path) -> io::Result<()> {
        self.relaunch_windows_with_notes(slots, executable)
            .map(|_| ())
    }

    pub(crate) fn relaunch_missing_windows(
        self,
        slots: &[String],
        executable: &Path,
    ) -> io::Result<()> {
        self.relaunch_missing_windows_with_notes(slots, executable)
            .map(|_| ())
    }

    pub(crate) fn relaunch_missing_windows_with_notes(
        self,
        slots: &[String],
        executable: &Path,
    ) -> io::Result<Option<String>> {
        self.relaunch_missing_window_outcomes(slots, executable)?
            .notes(slots, false)
    }

    pub(crate) fn relaunch_missing_window_outcomes(
        self,
        slots: &[String],
        executable: &Path,
    ) -> io::Result<WindowRestoreOutcomes> {
        require_owned_runtime_directory(&self.runtime)?;
        self.relaunch_selected_windows(slots, executable, |guard, slot| {
            if guard.saved_window_lease(slot)?.is_some() {
                return Ok(false);
            }
            #[cfg(target_os = "linux")]
            if guard.reconnecting_slot(slot, executable)?.is_some() {
                return Ok(false);
            }
            Ok(true)
        })
    }

    fn saved_window_lease(&self, slot: &str) -> io::Result<Option<PathBuf>> {
        validate_window_slot(slot)?;
        let lease = self.runtime.join(slot_lock_name(slot));
        Ok(private_lock_is_held(&lease)?.then_some(lease))
    }

    #[cfg(target_os = "linux")]
    fn reconnecting_slot(
        &self,
        slot: &str,
        image: &Path,
    ) -> io::Result<Option<(VerifiedWindow, String)>> {
        let lock = device_reconnect_lock_path(slot)?;
        if !private_lock_is_held(&lock)? {
            return Ok(None);
        }
        let Some(device) = window_device_identity(&self.runtime, slot, &crate::device::list()?)?
        else {
            return Ok(None);
        };
        let owner = verified_window_lease_owner(&lock, Path::new("/proc"), slot)?;
        Ok(owner
            .filter(|owner| owner.executable == image)
            .map(|owner| (owner, device)))
    }

    #[cfg(any(target_os = "macos", test))]
    pub(crate) fn verify_cutover_windows(&self, slots: &[String], image: &Path) -> io::Result<()> {
        require_owned_runtime_directory(&self.runtime)?;
        let started = Instant::now();
        for slot in slots {
            self.verify_cutover_window(slot, image, started, None)?;
        }
        Ok(())
    }

    /// Keep the reacquired fence through the caller's daemon verification.
    /// An acquisition error is reported alongside successful launch notes.
    pub(crate) fn verify_reopened_window_outcomes(
        slots: &[String],
        image: &Path,
        recheck_job: Option<&str>,
        policy: WindowRestorePolicy,
    ) -> (Option<Self>, io::Result<WindowRestoreOutcomes>) {
        match Self::acquire_for_cutover() {
            Ok(mut guard) => {
                guard.restore_policy = policy;
                let verified = guard.verify_cutover_window_outcomes(slots, image, recheck_job);
                (Some(guard), verified)
            }
            Err(error) => (None, Err(error)),
        }
    }

    pub(crate) fn verify_cutover_window_outcomes(
        &self,
        slots: &[String],
        image: &Path,
        recheck_job: Option<&str>,
    ) -> io::Result<WindowRestoreOutcomes> {
        require_owned_runtime_directory(&self.runtime)?;
        let started = Instant::now();
        let mut outcomes = WindowRestoreOutcomes::default();
        for slot in slots {
            let outcome = self.verify_cutover_window(slot, image, started, recheck_job);
            outcomes.by_slot.insert(slot.clone(), outcome);
        }
        Ok(outcomes)
    }

    fn verify_cutover_window(
        &self,
        slot: &str,
        image: &Path,
        started: Instant,
        recheck_job: Option<&str>,
    ) -> io::Result<RestoredWindow> {
        #[cfg(target_os = "linux")]
        let deadline = {
            let _ = started;
            Instant::now() + crate::control::ui_launch_timeout(true)?
        };
        #[cfg(target_os = "macos")]
        let deadline = started + CUTOVER_READY_TIMEOUT + ACTIVATION_IO_TIMEOUT;
        let owner = match self.saved_window_lease(slot)? {
            Some(lease) => verified_window_lease_owner(&lease, Path::new("/proc"), slot)?,
            None => None,
        };
        let Some(owner) = owner else {
            #[cfg(target_os = "linux")]
            if let Some((owner, device)) = self.reconnecting_slot(slot, image)? {
                let note = device_reconnect_reason(&owner, slot, &device);
                if owner.still_owns_lease()? {
                    return Ok(RestoredWindow::Reconnecting { device, note });
                }
            }
            return Err(io::Error::other(
                "A saved window has no matching restored owner",
            ));
        };
        if owner.executable != image {
            return Err(io::Error::other(
                "A saved window has no matching restored owner",
            ));
        }
        let ready = request_cutover_window(&self.runtime, slot, &owner, deadline, "update-ready");
        #[cfg(target_os = "macos")]
        let _ = recheck_job;
        #[cfg(target_os = "linux")]
        if let (Some(job), Err(first)) = (recheck_job, &ready)
            && first.kind() == io::ErrorKind::Other
            && first
                .to_string()
                .starts_with(UI_LAUNCH_RECOVERY_INCOMPLETE_PREFIX)
        {
            if !owner.still_owns_lease()? {
                return Err(io::Error::other("A saved window is still reopening"));
            }
            let deadline = Instant::now() + CUTOVER_READY_TIMEOUT + ACTIVATION_IO_TIMEOUT;
            let request = format!("update-recheck {job}");
            return match request_cutover_window(&self.runtime, slot, &owner, deadline, &request) {
                // An older activation listener replies with a bare "error".
                Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                    Err(io::Error::other(format!(
                        "Window {slot}: {first}. Save your work and reopen this same window after resolving the reported problem, then retry verification."
                    )))
                }
                result => result.map(RestoredWindow::Ready),
            };
        }
        #[cfg(target_os = "linux")]
        {
            // An attach-only window can already be available and showing its
            // recovery notice. The authenticated reply keeps the update
            // unresolved while proving this window reached its usable state.
            if let Err(error) = &ready
                && recheck_job.is_none()
                && self.restore_policy == WindowRestorePolicy::ExistingOnly
                && error.kind() == io::ErrorKind::Other
                && error
                    .to_string()
                    .starts_with(UI_LAUNCH_RECOVERY_INCOMPLETE_PREFIX)
                && owner.still_owns_lease()?
            {
                return Ok(RestoredWindow::AvailableWithRecoveryNotice(
                    error.to_string(),
                ));
            }
            ready.map(RestoredWindow::Ready)
        }
        #[cfg(target_os = "macos")]
        {
            ready.map(|_| RestoredWindow::Opened)
        }
    }

    fn relaunch_windows_with_notes(
        self,
        slots: &[String],
        executable: &Path,
    ) -> io::Result<Option<String>> {
        self.relaunch_selected_windows(slots, executable, |_, _| Ok(true))?
            .notes(slots, false)
    }

    pub(super) fn relaunch_selected_windows(
        mut self,
        slots: &[String],
        executable: &Path,
        should_launch: impl Fn(&Self, &str) -> io::Result<bool>,
    ) -> io::Result<WindowRestoreOutcomes> {
        let mut planned = Vec::new();
        let mut outcomes = WindowRestoreOutcomes::default();
        for slot in slots {
            match should_launch(&self, slot) {
                Ok(true) => planned.push(slot),
                Ok(false) => (),
                Err(error) => {
                    outcomes.failed_lease_check = true;
                    outcomes.by_slot.insert(slot.clone(), Err(error));
                }
            }
        }
        // Resolve device window identities and refresh their .device mtimes
        // while the exclusive launch fence is still held so concurrently
        // launching sibling windows cannot sweep or reap them during startup.
        let devices = crate::device::list();
        let mut launch_plan: Vec<(&String, Option<String>)> = Vec::with_capacity(planned.len());
        let mut failures: Vec<(&String, Option<String>, io::Error)> = Vec::new();
        for slot in planned {
            if slot.starts_with("device-") {
                touch_device_identity_file(&self.runtime, slot);
                let resolved = devices
                    .as_ref()
                    .map_err(|error| io::Error::new(error.kind(), error.to_string()))
                    .and_then(|list| window_device_identity(&self.runtime, slot, list));
                match resolved {
                    Ok(device_name) => launch_plan.push((slot, device_name)),
                    Err(error) => failures.push((slot, None, error)),
                }
            } else {
                launch_plan.push((slot, None));
            }
        }
        self.prepared.clear();
        self.release_launch_fence()?;
        self.closed.clear();
        let launch_results: Vec<(&String, Option<String>, io::Result<Option<String>>)> =
            if launch_plan.len() <= 1 {
                launch_plan
                    .into_iter()
                    .map(|(slot, device_name)| {
                        let result =
                            self.launch_saved_window(executable, slot, device_name.as_deref());
                        (slot, device_name, result)
                    })
                    .collect()
            } else {
                let this = &self;
                std::thread::scope(|scope| {
                    let handles: Vec<(&String, _)> = launch_plan
                        .into_iter()
                        .map(|(slot, device_name)| {
                            let handle = scope.spawn(move || {
                                let result = this.launch_saved_window(
                                    executable,
                                    slot,
                                    device_name.as_deref(),
                                );
                                (device_name, result)
                            });
                            (slot, handle)
                        })
                        .collect();
                    handles
                        .into_iter()
                        .map(|(slot, handle)| match handle.join() {
                            Ok((device_name, result)) => (slot, device_name, result),
                            Err(_) => (
                                slot,
                                None,
                                Err(io::Error::other("window launch thread panicked")),
                            ),
                        })
                        .collect()
                })
            };
        for (slot, device_name, result) in launch_results {
            match result {
                Ok(note) => {
                    outcomes
                        .by_slot
                        .insert(slot.clone(), Ok(RestoredWindow::Ready(note)));
                }
                Err(error) => failures.push((slot, device_name, error)),
            }
        }
        let devices = devices.unwrap_or_default();
        for (slot, pre_resolved_device, error) in failures {
            let device = pre_resolved_device
                .or_else(|| {
                    window_device_identity(&self.runtime, slot, &devices)
                        .ok()
                        .flatten()
                })
                .filter(|_| device_reconnect_shown(slot));
            outcomes
                .by_slot
                .insert(slot.clone(), classify_window_launch_error(error, device));
        }
        Ok(outcomes)
    }

    fn launch_saved_window(
        &self,
        executable: &Path,
        slot: &str,
        device_name: Option<&str>,
    ) -> io::Result<Option<String>> {
        launch_window_at_with_device(
            executable,
            slot,
            self.restore_policy,
            device_name,
            #[cfg(target_os = "linux")]
            self.close
                .displays
                .as_ref()
                .and_then(|displays| displays.slots.get(slot)),
        )
    }

    fn release_launch_fence(&mut self) -> io::Result<()> {
        if let Some(lock) = &self.lock {
            // A child between fork and exec must not extend this transaction.
            lock.unlock()?;
        }
        self.lock.take();
        Ok(())
    }
}

pub(super) fn request_cutover_window(
    runtime: &Path,
    slot: &str,
    owner: &VerifiedWindow,
    deadline: Instant,
    action: &str,
) -> io::Result<Option<String>> {
    let mut stream = connect_cutover_window(runtime, slot, deadline)?;
    let peer = crate::pinned_process::peer_credentials(&stream)?;
    if peer.uid != current_uid() || peer.pid != owner.pid {
        return Err(io::Error::other(
            "A saved window changed its restored owner",
        ));
    }
    stream.set_write_timeout(Some(ACTIVATION_IO_TIMEOUT))?;
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .filter(|remaining| !remaining.is_zero())
        .ok_or_else(|| io::Error::other("Saved windows are still reopening"))?;
    writeln!(stream, "{action}")?;
    #[cfg(target_os = "linux")]
    let result = crate::control::read_ui_launch_handshake(&mut stream, remaining)?;
    #[cfg(target_os = "macos")]
    let result = {
        stream.set_read_timeout(Some(remaining))?;
        if read_capped_line(&stream)? != UI_LAUNCH_READY {
            return Err(io::Error::other("A saved window is still reopening"));
        }
        None
    };
    if !owner.still_owns_lease()? {
        return Err(io::Error::other("A saved window is still reopening"));
    }
    Ok(result)
}

// The reconnect helper carries the original startup failure in its launch
// request. Only the matched screen's leased process can supply that note.
#[cfg(target_os = "linux")]
pub(super) const RECONNECT_COMMAND_LIMIT: u64 = 32 * 1024;

#[cfg(target_os = "linux")]
pub(super) fn device_reconnect_reason(
    owner: &VerifiedWindow,
    slot: &str,
    device: &str,
) -> Option<String> {
    let mut arguments = Vec::new();
    File::open(format!("/proc/{}/cmdline", owner.pid))
        .ok()?
        .take(RECONNECT_COMMAND_LIMIT + 1)
        .read_to_end(&mut arguments)
        .ok()?;
    parse_device_reconnect_reason(&arguments, slot, device)
}

#[cfg(target_os = "linux")]
pub(super) fn parse_device_reconnect_reason(
    arguments: &[u8],
    slot: &str,
    device: &str,
) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct ReconnectRequest {
        device: String,
        slot: String,
        reason: String,
    }

    if arguments.len() as u64 > RECONNECT_COMMAND_LIMIT {
        return None;
    }
    let mut arguments = arguments.strip_suffix(&[0])?.split(|byte| *byte == 0);
    arguments.next()?;
    if arguments.next()? != DEVICE_RECONNECT_MODE.as_bytes() {
        return None;
    }
    let request: ReconnectRequest = serde_json::from_slice(arguments.next()?).ok()?;
    if arguments.next().is_some()
        || request.slot != slot
        || request.device != device
        || request.reason.is_empty()
        || request.reason.len() > 4096
    {
        return None;
    }
    Some(request.reason.replace('\n', " "))
}

/// A naturally opened window can take its lease before binding activation.
pub(super) fn connect_cutover_window(
    runtime: &Path,
    slot: &str,
    deadline: Instant,
) -> io::Result<UnixStream> {
    use std::os::fd::AsFd;

    let path = runtime.join(slot_socket_name(slot));
    if let Ok(stream) = connect_activation_socket(&path) {
        return Ok(stream);
    }
    let directory = File::open(runtime)?;
    let watches = crate::fs_watch::FileWatches::shared()
        .ok_or_else(|| io::Error::other("Cannot follow saved window startup"))?;
    loop {
        let watch = watches
            .watch(&directory)
            .ok_or_else(|| io::Error::other("Cannot follow saved window startup"))?;
        match connect_activation_socket(&path) {
            Ok(stream) => return Ok(stream),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) => {}
            Err(error) => return Err(error),
        }
        if !crate::descriptor::wait_for_activity(watch.as_fd(), libc::POLLIN, Some(deadline))? {
            return Err(io::Error::other(
                "A saved window is still opening its activation socket",
            ));
        }
    }
}

/// Whether device window `slot`, which just failed to start, put up the
/// screen that explains it. The window starts that screen as it exits.
pub(super) fn device_reconnect_shown(slot: &str) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        if device_reconnect_showing(slot) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// A device reconnect screen explains the launch failure at the window.
pub(super) fn classify_window_launch_error(
    error: io::Error,
    reconnecting_device: Option<String>,
) -> io::Result<RestoredWindow> {
    match reconnecting_device {
        Some(device) => Ok(RestoredWindow::Reconnecting {
            device,
            note: Some(error.to_string()),
        }),
        None => Err(error),
    }
}

/// What the update reports when windows did not reopen cleanly. Someone reads
/// this: the launcher's handshake prefix goes, and windows stopped by the same
/// thing share one sentence instead of repeating it per window.
pub fn relaunch_failure(windows: usize, errors: &[(&str, String)]) -> String {
    window_failures(errors, Some(windows))
}

pub(super) fn window_failures(
    errors: &[(impl AsRef<str>, String)],
    common_to_all: Option<usize>,
) -> String {
    let mut groups: Vec<(Vec<&str>, String)> = Vec::new();
    for (slot, error) in errors {
        let text = error
            .strip_prefix(UI_LAUNCH_RECOVERY_INCOMPLETE_PREFIX)
            .unwrap_or(error);
        let mut chars = text.chars();
        let reason = chars
            .next()
            .map(|first| first.to_uppercase().chain(chars).collect::<String>())
            .unwrap_or_default();
        match groups.iter_mut().find(|(_, known)| *known == reason) {
            Some((slots, _)) => slots.push(slot.as_ref()),
            None => groups.push((vec![slot.as_ref()], reason)),
        }
    }
    if let [(slots, reason)] = groups.as_slice()
        && Some(slots.len()) == common_to_all
    {
        return reason.clone();
    }
    groups
        .iter()
        .map(|(slots, reason)| format!("{}: {reason}", slots.join(", ")))
        .collect::<Vec<_>>()
        .join("; ")
}

pub const INSTALL_GUARD_ENV: &str = "CAGENTS_UI_UPDATE_GUARD_FD";
pub(crate) fn update_recovery_fences() -> io::Result<(PathBuf, PathBuf)> {
    let runtime = runtime_directory()?;
    Ok((
        runtime.join(format!("{APPLICATION_LOCK_FILE}.update")),
        runtime.join(APPLICATION_LOCK_FILE),
    ))
}
pub(super) const INSTALL_GUARD_FD: i32 = 197;

/// Verify the inherited open-file description owns the active exclusive fence.
/// Do not wrap it in OwnedLock: dropping a validator must not unlock its parent.
pub fn validate_install_guard() -> io::Result<()> {
    validate_install_fence(true)
}

/// Staging owns the same authenticated launch fence without closing modern windows.
pub fn validate_stage_guard() -> io::Result<()> {
    validate_install_fence(false)
}

/// Keep legacy-window exclusion from Parked through the daemon's readiness
/// acknowledgement, even if the coordinator releases its own description.
#[cfg(all(target_os = "macos", feature = "host"))]
pub(crate) fn reserve_standby_legacy_fence() -> io::Result<OwnedLock> {
    owned_lock(
        &runtime_directory()?.join(APPLICATION_LOCK_FILE),
        libc::LOCK_SH | libc::LOCK_NB,
    )
}

pub(super) fn validate_install_fence(require_closed: bool) -> io::Result<()> {
    use std::os::fd::BorrowedFd;
    if env::var(INSTALL_GUARD_ENV).ok().as_deref() != Some("197") {
        return Err(io::Error::other("installer has no inherited update fence"));
    }
    if unsafe { libc::fcntl(INSTALL_GUARD_FD, libc::F_GETFD) } == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: F_GETFD established that the descriptor exists; clone it rather
    // than taking ownership of the descriptor shared with our parent.
    let inherited = unsafe { BorrowedFd::borrow_raw(INSTALL_GUARD_FD) }.try_clone_to_owned()?;
    let inherited = File::from(inherited);
    let runtime = runtime_directory()?;
    let path = runtime.join(format!("{APPLICATION_LOCK_FILE}.update"));
    #[cfg(target_os = "linux")]
    {
        let expected = fs::symlink_metadata(&path)?;
        let actual = inherited.metadata()?;
        if !actual.is_file()
            || actual.uid() != current_uid()
            || actual.mode() & 0o077 != 0
            || actual.nlink() != 1
            || !expected.is_file()
            || actual.dev() != expected.dev()
            || actual.ino() != expected.ino()
        {
            return Err(io::Error::other(
                "installer inherited a different update fence",
            ));
        }
        match owned_lock(&path, libc::LOCK_SH | libc::LOCK_NB) {
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => (),
            Ok(_) => return Err(io::Error::other("installer update fence is not held")),
            Err(error) => return Err(error),
        }
        if unsafe { libc::flock(INSTALL_GUARD_FD, libc::LOCK_EX | libc::LOCK_NB) } == -1 {
            return Err(io::Error::other("installer does not own the update fence"));
        }
    }
    #[cfg(target_os = "macos")]
    crate::flock::verify_inherited_exclusive_at(&inherited, &path)?;
    if require_closed && !running_window_slots(&runtime)?.is_empty() {
        return Err(io::Error::other(
            "application windows have not finished closing",
        ));
    }
    let _legacy = owned_lock(
        &runtime.join(APPLICATION_LOCK_FILE),
        libc::LOCK_SH | libc::LOCK_NB,
    )?;
    Ok(())
}

impl UiUpdateGuard {
    /// Has the windows that prepared to close stay open. One that is closing
    /// already is gone once this returns.
    pub(crate) fn cancel_prepared_windows(&mut self) {
        for slot in std::mem::take(&mut self.prepared) {
            if update_window(
                &self.runtime,
                &slot,
                "update-cancel",
                Duration::from_secs(2),
            )
            .is_ok()
            {
                // A UI that already accepted Commit must refuse cancellation.
                self.closed.retain(|candidate| *candidate != slot);
            }
        }
        // A committed close is already on its bounded LSP teardown path.
        // Wait for that lease before reopening, rather than racing a still-live
        // process and silently losing its relaunch.
        let deadline = std::time::Instant::now() + COMMITTED_WINDOW_EXIT_TIMEOUT;
        while !self.closed.is_empty()
            && running_window_slots(&self.runtime)
                .is_ok_and(|live| self.closed.iter().any(|slot| live.contains(slot)))
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

impl Drop for UiUpdateGuard {
    fn drop(&mut self) {
        self.cancel_prepared_windows();
        let devices = crate::device::list().unwrap_or_default();
        let closed_devices: Vec<(String, Option<String>)> = self
            .closed
            .iter()
            .filter_map(|slot| {
                if slot.starts_with("device-") {
                    touch_device_identity_file(&self.runtime, slot);
                }
                window_device_identity(&self.runtime, slot, &devices)
                    .ok()
                    .map(|device| (slot.clone(), device))
            })
            .collect();
        let _ = self.release_launch_fence();
        for (slot, device) in &closed_devices {
            if let Some(executable) = &self.fallback_executable {
                let _ = self.launch_saved_window(executable, slot, device.as_deref());
            } else if let Ok(executable) = crate::companion::Product::Ui.beside_current() {
                let _ = self.launch_saved_window(&executable, slot, device.as_deref());
            }
        }
        let _ = self._legacy_fence.unlock();
    }
}
