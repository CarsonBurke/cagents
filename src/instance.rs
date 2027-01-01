use crate::companion::Product;
#[cfg(all(test, target_os = "linux"))]
use crate::flock::fdinfo_owns_lock as fdinfo_owns_slot;
#[cfg(target_os = "linux")]
use crate::flock::process_owns_lock as process_owns_slot;
use crate::pinned_process::PinnedProcess;
use std::{
    collections::BTreeMap,
    env,
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
            net::UnixStream,
        },
    },
    path::{Path, PathBuf},
    process,
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
#[cfg(feature = "ui")]
use std::{
    os::unix::{fs::FileTypeExt, net::UnixListener},
    sync::Arc,
    thread::{self, JoinHandle},
};

mod daemon_admission;
mod ui_update_guard;
#[cfg(all(target_os = "macos", feature = "host"))]
pub(crate) use ui_update_guard::reserve_standby_legacy_fence;
#[cfg(test)]
#[allow(unused_imports)]
pub(crate) use ui_update_guard::update_drains_in;
#[allow(unused_imports)]
use ui_update_guard::*;
pub use ui_update_guard::{
    INSTALL_GUARD_ENV, UiUpdateGuard, UpdateDrain, relaunch_failure, update_drains,
    update_holds_new_work, update_in_progress, validate_install_guard, validate_stage_guard,
};
#[cfg(feature = "host")]
pub use ui_update_guard::{UpdateFenceRelease, update_fence_held_in};
pub(crate) use ui_update_guard::{
    WindowRefusal, update_recovery_fences, verified_window_restore_notes,
};
#[cfg(target_os = "linux")]
mod window_display;
#[cfg(target_os = "linux")]
pub(crate) use window_display::{WindowDisplay, WindowDisplays};
#[cfg(target_os = "macos")]
pub(crate) mod ui_startup;
#[cfg(all(target_os = "macos", feature = "ui"))]
pub use ui_startup::connect_ui_launcher;
pub mod state_claim;
#[doc(hidden)]
pub mod ui_options;
pub use daemon_admission::DAEMON_FENCE_ENV;
#[cfg(feature = "host")]
pub use daemon_admission::DaemonAdmissionGuard;
pub use daemon_admission::DaemonStillStarting;
#[cfg(feature = "host")]
#[doc(hidden)]
pub use daemon_admission::admission_may_wait_for_fence;
pub(crate) use daemon_admission::has_inherited_fence;
#[doc(hidden)]
pub use daemon_admission::inherit_daemon_fence;
#[cfg(any(feature = "host", test))]
pub use daemon_admission::{AdmissionFence, PassedFence};
pub(crate) use daemon_admission::{LaunchFence, daemon_launch_is_updating};

pub use crate::instance_identity::{
    APPLICATION_NAME, COPIED_DATA, DEVELOPMENT_INSTANCE_ENV, IS_DEVELOPMENT, NAME,
    RUNTIME_SUBDIRECTORY, STORAGE_NAME, daemon_lock_in, development_instance, keep_to,
    project_dirs, runtime_subdirectory, settings_path, storage_name,
};
#[cfg(target_os = "macos")]
pub(crate) use crate::user_runtime::darwin_runtime_base;
pub(crate) use crate::user_runtime::exclusive_lock_is_held;
pub use crate::user_runtime::{
    OwnedLock, owned_file_lock, owned_lock, runtime_base, runtime_directory,
};
use crate::user_runtime::{
    PRIVATE_FILE_MODE, current_uid, open_owned_lock, require_owned_runtime_directory,
};
use thiserror::Error;

const APPLICATION_LOCK_FILE: &str = if IS_DEVELOPMENT {
    "cagents-development-ui.lock"
} else {
    "cagents-ui.lock"
};
#[doc(hidden)]
pub const ACTIVATION_SOCKET_FILE: &str = if IS_DEVELOPMENT {
    "cagents-development-ui.activate"
} else {
    "cagents-ui.activate"
};
const ACTIVATION_IO_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_ACTIVATION_LINE_BYTES: usize = 4096;
/// The longest answer to a [`UiUpdateRequest`] that its updater reads: a line
/// without its end.
#[cfg(feature = "ui")]
pub const MAX_UPDATE_ANSWER_BYTES: usize = MAX_ACTIVATION_LINE_BYTES - 1;
#[cfg(feature = "ui")]
const PRIVATE_SOCKET_MODE: libc::mode_t = 0o600;
#[cfg(target_os = "linux")]
const LEASE_CAPABLE_PROCESS_NAME: &str = "cagents-ui-v2";
#[cfg(target_os = "linux")]
const LEGACY_PROCESS_NAME: &str = "cagents-ui";
/// The modes `cagents-ui` spawns itself with, each its first argument. None of
/// them takes the window lease or opens the session store.
pub const CONFIRM_DAEMON_STOP_MODE: &str = "--confirm-daemon-stop";
pub const STARTUP_ERROR_MODE: &str = "--startup-error";
pub const STARTUP_UPDATE_MODE: &str = "--startup-update";
pub const STARTUP_WAIT_MODE: &str = "--startup-wait";
/// The wait notice for a closed window whose process is still finishing.
pub const STARTUP_WAIT_CLOSING: &str = "--closing";
pub const RENDER_PAGE_MODE: &str = "--internal-render-page";
pub const RENDER_DIAGRAM_MODE: &str = "--internal-render-diagram";
/// A device window that could not reopen explains why and tries again.
pub const DEVICE_RECONNECT_MODE: &str = "--device-reconnect";
/// Sees to the first moments of a window's next program, and starts the
/// window again with the arguments behind it if that one crashes.
pub const WATCH_WINDOW_MODE: &str = "--watch-window";
#[cfg(target_os = "linux")]
const HELPER_MODES: [&str; 8] = [
    CONFIRM_DAEMON_STOP_MODE,
    STARTUP_ERROR_MODE,
    STARTUP_UPDATE_MODE,
    STARTUP_WAIT_MODE,
    RENDER_PAGE_MODE,
    RENDER_DIAGRAM_MODE,
    DEVICE_RECONNECT_MODE,
    WATCH_WINDOW_MODE,
];
const LEASE_MARKER_FILE: &str = ".cagents-ui-lease-v1";
#[cfg(feature = "full")]
const PEER_PACKAGE_DIRECTORY: &str = "/usr/libexec/cagents-browserless";
#[cfg(not(feature = "full"))]
const PEER_PACKAGE_DIRECTORY: &str = "/usr/libexec/cagents";
pub const UI_LAUNCH_HANDSHAKE_ENV: &str = "CAGENTS_UI_LAUNCH_HANDSHAKE";
/// Older launchers understand only the final ready/error response. Progress
/// requires a separate explicit capability to keep their stdout protocol valid.
pub const UI_LAUNCH_RECOVERY_PROGRESS_ENV: &str = "CAGENTS_UI_LAUNCH_RECOVERY_PROGRESS";
/// A newer launcher can receive pane notes with the successful acknowledgement.
pub(crate) const UI_LAUNCH_PANE_NOTES_ENV: &str = "CAGENTS_UI_LAUNCH_PANE_NOTES";
/// Set for the `cagents ui` that the startup error dialog or the tray runs,
/// which nobody typed in a terminal.
pub const UI_LAUNCH_FROM_APP_ENV: &str = "CAGENTS_UI_LAUNCH_FROM_APP";
/// What a launcher tells the window it starts, and no other program behind that window.
pub const UI_LAUNCH_ENVIRONMENT: [&str; 5] = [
    UI_LAUNCH_HANDSHAKE_ENV,
    UI_LAUNCH_RECOVERY_PROGRESS_ENV,
    UI_LAUNCH_PANE_NOTES_ENV,
    UI_LAUNCH_FROM_APP_ENV,
    UI_LAUNCH_DEVICE_FAILURE_ENV,
];
pub const UI_LAUNCH_READY: &str = "ready";
pub(crate) const UI_LAUNCH_PANE_NOTES_PREFIX: &str = "ready-with-pane-notes: ";
pub const UI_LAUNCH_ERROR_PREFIX: &str = "error: ";
pub(crate) const UI_LAUNCH_DEVICE_FAILURE_ENV: &str = "CAGENTS_UI_LAUNCH_DEVICE_FAILURE";
pub(crate) const UI_LAUNCH_DEVICE_FAILURE_PREFIX: &str = "device-failure: ";
/// A usable recovery window remains open while the updater reports failure.
pub const UI_LAUNCH_RECOVERY_INCOMPLETE_PREFIX: &str = "recovery-incomplete: ";
/// One bounded inventory announcement extends startup, without claiming ready.
pub const UI_LAUNCH_RECOVERY_PROGRESS_PREFIX: &str = "recovering: ";

pub const PRIMARY_WINDOW: &str = "primary";
static WINDOW_SLOT: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Recovery windows may display existing owners and retained history, while
/// provider starts continue to require an explicit action in the pane.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(target_os = "linux", derive(serde::Serialize, serde::Deserialize))]
pub enum WindowRestorePolicy {
    #[default]
    Ordinary,
    ExistingOnly,
}

pub const RESTORE_EXISTING_ONLY_ARGUMENT: &str = "--restore-existing-only";
/// Passed by a window that opens another window and shows, itself, why that
/// failed, such as a device running another cagents version with the update
/// that fixes it. The new window then leaves its startup failure to the
/// caller rather than opening a startup error dialog beside it.
pub const CALLER_REPORTS_STARTUP_FAILURE_ARGUMENT: &str = "--caller-reports-startup-failure";
struct WindowRestore {
    launch: WindowRestorePolicy,
    finished: AtomicBool,
}
static WINDOW_RESTORE_POLICY: OnceLock<WindowRestore> = OnceLock::new();

/// Set once from this UI process's argv. A launch policy is never inherited by
/// ordinary children through an environment marker.
pub fn initialize_window_restore_policy(policy: WindowRestorePolicy) -> io::Result<()> {
    let selected = WINDOW_RESTORE_POLICY.get_or_init(|| WindowRestore {
        launch: policy,
        finished: AtomicBool::new(false),
    });
    if selected.launch != policy {
        return Err(io::Error::other(
            "window restore policy already initialized",
        ));
    }
    Ok(())
}

pub fn window_restore_policy() -> WindowRestorePolicy {
    WINDOW_RESTORE_POLICY
        .get()
        .map_or(WindowRestorePolicy::Ordinary, |restore| {
            if restore.finished.load(Ordering::Acquire) {
                WindowRestorePolicy::Ordinary
            } else {
                restore.launch
            }
        })
}

pub fn window_launch_restore_policy() -> WindowRestorePolicy {
    WINDOW_RESTORE_POLICY
        .get()
        .map_or(WindowRestorePolicy::Ordinary, |restore| restore.launch)
}

/// The startup gate reached its saved-pane verdict, including an incomplete
/// recovery. Later work uses ordinary admission; already-issued pane tasks
/// retain their explicitly captured attachment-only intent.
pub fn finish_window_restore() {
    if let Some(restore) = WINDOW_RESTORE_POLICY.get() {
        restore.finished.store(true, Ordering::Release);
    }
}

pub fn window_slot() -> &'static str {
    WINDOW_SLOT
        .get()
        .map(String::as_str)
        .unwrap_or(PRIMARY_WINDOW)
}

/// Whether opening the app, or this window's device, opens this window again
/// with what it saved. Any other window comes back only when it is asked for
/// by name, or when a new one happens to take its slot.
pub fn window_comes_back() -> bool {
    slot_comes_back(
        window_slot(),
        crate::device::selected().map(|device| device.name.as_str()),
    )
}

fn slot_comes_back(slot: &str, device: Option<&str>) -> bool {
    match device {
        None => slot == PRIMARY_WINDOW,
        Some(device) => slot == crate::device::scoped_window_slot(device, PRIMARY_WINDOW),
    }
}

pub fn validate_window_slot(slot: &str) -> io::Result<()> {
    if slot == "update"
        || slot.is_empty()
        || slot.len() > 40
        || !slot
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "window name must contain 1–40 ASCII letters, digits, hyphens or underscores",
        ));
    }
    Ok(())
}

pub(crate) fn slot_lock_name(slot: &str) -> String {
    format!("{APPLICATION_LOCK_FILE}.{slot}")
}

/// Held while a screen explains why device window `slot` did not open.
pub(crate) fn device_reconnect_lock_name(slot: &str) -> String {
    format!("{APPLICATION_LOCK_FILE}-reconnect-{slot}")
}

/// Where that screen is asked to come forward. The window it opens listens on
/// its slot's own socket, so this is another.
fn device_reconnect_socket_name(slot: &str) -> String {
    format!("{ACTIVATION_SOCKET_FILE}-reconnect-{slot}")
}

pub(crate) fn device_identity_file_name(slot: &str) -> String {
    format!("{ACTIVATION_SOCKET_FILE}.{slot}.device")
}

fn remove_device_identity_file(runtime: &Path, slot: &str) {
    let path = runtime.join(device_identity_file_name(slot));
    if let Ok(meta) = fs::symlink_metadata(&path)
        && meta.is_file()
        && meta.uid() == current_uid()
    {
        let _ = fs::remove_file(&path);
    }
}

/// Refresh mtime on a preserved `.device` identity file so concurrent window
/// relaunches cannot mistake a long-lived device window's identity file for a
/// dead stale entry during the grace period.
fn touch_device_identity_file(runtime: &Path, slot: &str) {
    let path = runtime.join(device_identity_file_name(slot));
    if let Ok(file) = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(&path)
        && let Ok(meta) = file.metadata()
        && meta.is_file()
        && meta.uid() == current_uid()
    {
        let _ = file.set_modified(std::time::SystemTime::now());
    }
}

const DEAD_DEVICE_FILE_GRACE: Duration = Duration::from_secs(60);

/// Removes what closed device windows left, except those in `reopening`.
fn clean_up_device_windows(runtime: &Path, reopening: &[String]) {
    if let Err(error) = sweep_dead_device_files_in(runtime, DEAD_DEVICE_FILE_GRACE, reopening) {
        tracing::debug!(%error, "could not sweep stale device runtime files");
    }
    if let Some(dirs) = project_dirs()
        && let Err(error) = crate::device::window_retirement::reap_stale_device_windows(
            dirs.data_dir(),
            runtime,
            DEAD_DEVICE_FILE_GRACE,
            Duration::from_secs(3600),
            reopening,
        )
    {
        tracing::debug!(%error, "could not reap stale device window directories");
    }
}

/// Sweep stale `{ACTIVATION_SOCKET_FILE}.{slot}.device` files whose slot lock
/// is unheld, whose window no screen waits to open, and whose modification
/// time is older than `min_age`. A failed update can still open those in
/// `reopening`, whose device only this file names.
fn sweep_dead_device_files_in(
    runtime: &Path,
    min_age: Duration,
    reopening: &[String],
) -> io::Result<usize> {
    require_owned_runtime_directory(runtime)?;
    let prefix = format!("{ACTIVATION_SOCKET_FILE}.");
    let suffix = ".device";
    let uid = current_uid();
    let now = std::time::SystemTime::now();
    let mut removed = 0;
    for entry in fs::read_dir(runtime)? {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some(slot) = name_str
            .strip_prefix(&prefix)
            .and_then(|rest| rest.strip_suffix(suffix))
        else {
            continue;
        };
        if validate_window_slot(slot).is_err() || reopening.iter().any(|name| name == slot) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file() || meta.uid() != uid {
            continue;
        }
        let old_enough = |meta: &fs::Metadata| {
            min_age.is_zero()
                || meta
                    .modified()
                    .ok()
                    .and_then(|modified| now.duration_since(modified).ok())
                    .is_some_and(|age| age >= min_age)
        };
        if !old_enough(&meta) {
            continue;
        }
        // Only sweep when both locks are absent or unheld. The screen's comes
        // first: the window it opens may be taking the slot lock now.
        let unheld = |name: String| -> io::Result<Option<OwnedLock>> {
            open_owned_lock_if_exists(&runtime.join(name))?
                .map(|file| owned_file_lock(file, libc::LOCK_EX | libc::LOCK_NB))
                .transpose()
        };
        let Ok(_reconnect_lock) = unheld(device_reconnect_lock_name(slot)) else {
            continue;
        };
        let Ok(_slot_lock) = unheld(slot_lock_name(slot)) else {
            continue;
        };
        // Hold the identity file exclusively before unlinking so concurrent
        // readers cannot observe a half-removed file. A window that closed for
        // an update since its age was read has made it new again.
        if let Ok(Some(file)) = open_owned_lock_if_exists(&path)
            && file.metadata().is_ok_and(|meta| old_enough(&meta))
            && let Ok(_id_lock) = owned_file_lock(file, libc::LOCK_EX | libc::LOCK_NB)
            && fs::remove_file(&path).is_ok()
        {
            removed += 1;
        }
    }
    Ok(removed)
}

fn open_owned_lock_if_exists(path: &Path) -> io::Result<Option<File>> {
    match OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => {
            let meta = file.metadata()?;
            if !meta.is_file() || meta.uid() != current_uid() {
                return Err(io::Error::other("unsafe runtime file"));
            }
            Ok(Some(file))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn slot_socket_name(slot: &str) -> String {
    if slot == PRIMARY_WINDOW {
        ACTIVATION_SOCKET_FILE.into()
    } else {
        format!("{ACTIVATION_SOCKET_FILE}.{slot}")
    }
}

fn destination_socket_name(destination: &crate::notifications::Destination) -> String {
    match destination.application {
        crate::notifications::Application::Cagents => slot_socket_name(&destination.window),
        crate::notifications::Application::Ceditor => {
            // Keep the editor's namespace independent and compact. Appending
            // it to the Cagents name exceeds sockaddr_un for ordinary isolated
            // development runtime directories and UUID window identities.
            let prefix = if IS_DEVELOPMENT {
                "ceditor-development.activate"
            } else {
                "ceditor.activate"
            };
            format!("{prefix}.{}", destination.window)
        }
    }
}

fn acquire_window_slot(path: &Path, mut wait: impl FnMut(Duration)) -> io::Result<OwnedLock> {
    let started = std::time::Instant::now();
    loop {
        let lock = open_owned_lock(path)?;
        match lock.try_lock() {
            Ok(()) => return Ok(OwnedLock::held(lock)),
            Err(fs::TryLockError::WouldBlock) => {}
            Err(fs::TryLockError::Error(error)) => return Err(error),
        }
        // Window leases are exclusive. Only shared status probes get a retry.
        let remaining = PEER_PROBE_ALLOWANCE.saturating_sub(started.elapsed());
        if remaining.is_zero() || exclusive_lock_is_held(&lock)? {
            return Err(io::Error::from_raw_os_error(libc::EWOULDBLOCK));
        }
        drop(lock);
        wait(PEER_PROBE_POLL.min(remaining));
    }
}

/// Expected contention with the installation coordinator, distinct from a
/// filesystem failure or a window that is already open.
#[derive(Debug, Error)]
#[error("an update is in progress")]
pub struct UpdateInProgress;

pub fn is_update_in_progress(error: &(dyn std::error::Error + 'static)) -> bool {
    caused_by::<UpdateInProgress>(error)
}

/// Whether a window gave up waiting for a daemon that is still starting.
pub fn is_daemon_still_starting(error: &(dyn std::error::Error + 'static)) -> bool {
    caused_by::<DaemonStillStarting>(error)
}

/// Whether the disk with this installation's data has no room for what a
/// daemon writes as it starts.
pub(crate) fn data_disk_is_full() -> bool {
    use std::os::unix::ffi::OsStrExt;
    /// What a new daemon writes takes more than this.
    const NEEDED_BYTES: u64 = 1024 * 1024;
    project_dirs()
        .and_then(|dirs| std::ffi::CString::new(dirs.data_dir().as_os_str().as_bytes()).ok())
        .and_then(|path| crate::device_stats::block_counts(&path))
        // Some file systems give no sizes at all.
        .is_some_and(|(unit, blocks, _, available)| {
            blocks > 0 && available.saturating_mul(unit) < NEEDED_BYTES
        })
}

fn caused_by<T: std::error::Error + 'static>(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut current = Some(error);
    while let Some(error) = current {
        if error.is::<T>()
            || error
                .downcast_ref::<io::Error>()
                .is_some_and(|error| error.get_ref().is_some_and(|inner| inner.is::<T>()))
        {
            return true;
        }
        current = error.source();
    }
    false
}

/// Observe an existing private lock without creating, repairing, or retaining
/// it. This is a point-in-time status observation, never launch admission.
#[doc(hidden)]
pub fn private_lock_is_held(path: &Path) -> io::Result<bool> {
    let named = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    let safe = |metadata: &fs::Metadata| {
        metadata.is_file()
            && metadata.uid() == current_uid()
            && metadata.mode() & 0o077 == 0
            && metadata.nlink() == 1
    };
    if !safe(&named) {
        return Err(io::Error::other("update ownership is unavailable"));
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)?;
    let opened = file.metadata()?;
    let same = |a: &fs::Metadata, b: &fs::Metadata| a.dev() == b.dev() && a.ino() == b.ino();
    if !safe(&opened) || !same(&named, &opened) {
        return Err(io::Error::other("update ownership changed"));
    }
    let held = exclusive_lock_is_held(&file)?;
    let current = fs::symlink_metadata(path)?;
    if !safe(&current) || !same(&opened, &current) {
        return Err(io::Error::other("update ownership changed"));
    }
    Ok(held)
}

#[doc(hidden)]
pub fn update_fence_path() -> io::Result<PathBuf> {
    Ok(daemon_admission::fence_path_in(&runtime_directory()?))
}

/// A slot owns its full workspace snapshot; terminal identifiers still refer to
/// the one shared daemon. The old global lock remains held shared, so older
/// exclusive-lease binaries cannot open any of these stores concurrently.
struct DeviceIdentityCleanup {
    runtime: PathBuf,
    slot: String,
}

impl Drop for DeviceIdentityCleanup {
    fn drop(&mut self) {
        // Preserve device window identity files when an update is actively
        // closing windows so relaunch_selected_windows can reopen them.
        let preserve_for_update = self.slot.starts_with("device-")
            && private_lock_is_held(&daemon_admission::fence_path_in(&self.runtime))
                .unwrap_or(true);
        if preserve_for_update {
            touch_device_identity_file(&self.runtime, &self.slot);
        } else {
            remove_device_identity_file(&self.runtime, &self.slot);
        }
    }
}

pub struct WindowLease {
    // Fields drop in order: _device_cleanup drops first while _slot is still
    // held exclusively, then the saved window's claim goes before the slot lock.
    _device_cleanup: DeviceIdentityCleanup,
    _state: Option<state_claim::StateClaim>,
    _legacy_fence: OwnedLock,
    _slot: OwnedLock,
    trial_takeover: bool,
}

impl WindowLease {
    /// Whether this lease was admitted for a verified trial window takeover.
    pub fn is_trial_takeover(&self) -> bool {
        self.trial_takeover
    }

    /// Take this window's lease, waiting quietly while a starting daemon
    /// holds the launch fence. See [`WindowLease::acquire_waiting`].
    pub fn acquire(new_window: bool, requested: Option<&str>) -> io::Result<Self> {
        Self::acquire_waiting(new_window, requested, &mut |_| {})
    }

    /// Take this window's lease during a daemon-verified window takeover while
    /// a trial version is running ahead of `current`.
    pub fn acquire_for_takeover(slot: &str) -> io::Result<Self> {
        Self::acquire_waiting_with(false, Some(slot), &mut |_| {}, true)
    }

    /// Take this window's lease. While a starting daemon holds the launch
    /// fence for its admission, wait for it: `waiting` hears each check that
    /// finds it still starting, with the time waited so far. An update fails
    /// at once with [`UpdateInProgress`]; a daemon that does not finish in
    /// time fails with [`DaemonStillStarting`].
    pub fn acquire_waiting(
        new_window: bool,
        requested: Option<&str>,
        waiting: &mut dyn FnMut(Duration),
    ) -> io::Result<Self> {
        Self::acquire_waiting_with(new_window, requested, waiting, false)
    }

    fn acquire_waiting_with(
        new_window: bool,
        requested: Option<&str>,
        waiting: &mut dyn FnMut(Duration),
        takeover: bool,
    ) -> io::Result<Self> {
        #[cfg(target_os = "macos")]
        let publication = if takeover {
            crate::install_guard::admit_darwin_trial_state_access()?
        } else {
            crate::install_guard::admit_darwin_state_access()?
        };
        #[cfg(target_os = "macos")]
        let require_state = publication.is_some();
        #[cfg(not(target_os = "macos"))]
        let require_state = false;
        // A window here would need a daemon here, which would refuse to serve
        // data a daemon in another runtime directory serves. Say so first:
        // that daemon's session, not this window, is what is in the way.
        if !crate::device::is_remote() {
            match state_claim::daemon_served_elsewhere(&daemon_lock_in(&runtime_directory()?)) {
                Ok(None) => {}
                Ok(Some(refusal)) => return Err(io::Error::other(refusal)),
                Err(error) => {
                    tracing::warn!(%error, "could not read which daemon serves this instance's data");
                }
            }
        }
        let claims = match state_claim::claims_directory() {
            Ok(claims) => Some(claims),
            Err(error) if require_state => return Err(error),
            Err(error) => {
                tracing::warn!(%error, "window claims are unavailable");
                None
            }
        };
        let runtime = runtime_directory()?;
        let (mut lease, slot) = Self::acquire_waiting_in(
            &runtime,
            claims.as_deref(),
            require_state,
            new_window,
            requested,
            daemon_admission::admission_wait_timeout(),
            waiting,
        )?;
        lease.trial_takeover = takeover;
        if let Some(device) = crate::device::selected() {
            let mut identity = owned_lock(
                &runtime.join(device_identity_file_name(&slot)),
                libc::LOCK_EX,
            )?;
            identity.set_len(0)?;
            identity.file_mut().write_all(device.name.as_bytes())?;
            identity.sync_all()?;
        } else {
            remove_device_identity_file(&runtime, &slot);
        }
        if matches!(
            private_lock_is_held(&daemon_admission::fence_path_in(&runtime)),
            Ok(false)
        ) {
            match crate::update::slots_to_reopen() {
                Ok(reopening) => clean_up_device_windows(&runtime, &reopening),
                Err(error) => {
                    tracing::debug!(%error, "could not tell which windows an update may reopen");
                }
            }
        }
        crate::worktree_cleanup::register_display_protection();
        // A window that let go of its slot may take the same one back.
        if WINDOW_SLOT.get_or_init(|| slot.clone()) != &slot {
            return Err(io::Error::other("window slot already initialized"));
        }
        Ok(lease)
    }

    #[cfg(test)]
    fn acquire_in(
        runtime: &Path,
        new_window: bool,
        requested: Option<&str>,
    ) -> io::Result<(Self, String)> {
        Self::acquire_waiting_in(
            runtime,
            None,
            false,
            new_window,
            requested,
            Duration::ZERO,
            &mut |_| {},
        )
    }

    /// `claims` is where windows claim their saved state, so that a window in
    /// another runtime directory cannot open the same saved window.
    fn acquire_waiting_in(
        runtime: &Path,
        claims: Option<&Path>,
        require_state: bool,
        new_window: bool,
        requested: Option<&str>,
        admission_timeout: Duration,
        waiting: &mut dyn FnMut(Duration),
    ) -> io::Result<(Self, String)> {
        require_owned_runtime_directory(runtime)?;
        let _launch = daemon_admission::shared_launch_fence(runtime, admission_timeout, waiting)?;
        if !IS_DEVELOPMENT && peer_ui_predates_lease(Path::new(PEER_PACKAGE_DIRECTORY)) {
            return Err(io::Error::other(
                "installed peer UI predates the shared-session lease; upgrade that package first",
            ));
        }
        mark_lease_capable_process()?;
        let legacy = share_application_lock(runtime)?;
        if !IS_DEVELOPMENT && legacy_ui_process_running(Path::new("/proc"), PEER_NAMING_PATIENCE)? {
            return Err(io::Error::other(ApplicationLeaseError::AlreadyRunning));
        }
        if let Some(slot) = requested {
            validate_window_slot(slot)?;
        }
        if let Some(claims) = claims {
            state_claim::prepare_claim_directory(claims, state_claim::Claimant::Window)?;
        }
        for index in 1..=1024 {
            let slot = requested.map(str::to_owned).unwrap_or_else(|| {
                if !new_window {
                    PRIMARY_WINDOW.into()
                } else {
                    format!("window-{}", index + 1)
                }
            });
            match acquire_window_slot(&runtime.join(slot_lock_name(&slot)), std::thread::sleep) {
                Ok(mut lock) => {
                    let state = match claims {
                        Some(claims) => match state_claim::claim_window_state_in(
                            claims,
                            &slot,
                            &runtime.join(slot_lock_name(&slot)),
                        ) {
                            Ok(claim) => Some(claim),
                            // Another session has this saved window open; a
                            // new window takes the next free one instead.
                            Err(error)
                                if new_window
                                    && requested.is_none()
                                    && state_claim::state_in_use(&error).is_some_and(
                                        state_claim::StateInUse::can_try_another_slot,
                                    ) =>
                            {
                                continue;
                            }
                            Err(error)
                                if require_state || state_claim::state_in_use(&error).is_some() =>
                            {
                                return Err(error);
                            }
                            // A claim that can't be taken for another reason,
                            // such as a read-only data directory, leaves the
                            // window as it was before claims.
                            Err(error) => {
                                tracing::warn!(%error, slot, "could not claim this window's saved state");
                                None
                            }
                        },
                        None => None,
                    };
                    daemon_admission::publish_capability(lock.file_mut())?;
                    return Ok((
                        Self {
                            _device_cleanup: DeviceIdentityCleanup {
                                runtime: runtime.to_path_buf(),
                                slot: slot.clone(),
                            },
                            _state: state,
                            _legacy_fence: legacy,
                            _slot: lock,
                            trial_takeover: false,
                        },
                        slot,
                    ));
                }
                Err(error)
                    if error.kind() == io::ErrorKind::WouldBlock
                        && new_window
                        && requested.is_none() => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    return Err(io::Error::other(ApplicationLeaseError::AlreadyRunning));
                }
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::other("all window slots are occupied"))
    }
}

/// The detached notice a starting window shows while it waits for the daemon,
/// with the lock that makes it the only one on screen.
static STARTUP_WAIT_NOTICE: std::sync::Mutex<Option<(process::Child, OwnedLock)>> =
    std::sync::Mutex::new(None);

/// Show a starting window's wait notice until [`dismiss_startup_wait_notice`].
///
/// Launches that wait together wait for the same daemon, so one notice speaks
/// for all of them: while another starting window shows one, this does
/// nothing. The lock outside the window slot namespace ends with its holder.
pub fn show_startup_wait_notice(
    spawn: impl FnOnce() -> io::Result<process::Child>,
) -> io::Result<()> {
    let lock = match owned_lock(
        &runtime_directory()?.join(format!("{APPLICATION_LOCK_FILE}-startup-notice")),
        libc::LOCK_EX | libc::LOCK_NB,
    ) {
        Ok(lock) => lock,
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
        Err(error) => return Err(error),
    };
    let notice = spawn()?;
    let previous = STARTUP_WAIT_NOTICE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .replace((notice, lock));
    if let Some((previous, _)) = previous {
        close_startup_wait_notice(previous);
    }
    Ok(())
}

/// Starts `executable`, a `cagents-ui`, as the wait notice that `kind` names.
pub fn spawn_startup_wait_notice(executable: &Path, kind: &[&str]) -> io::Result<process::Child> {
    use std::os::unix::process::CommandExt as _;
    let parent = process::id();
    let mut command = process::Command::new(executable);
    command
        .arg(STARTUP_WAIT_MODE)
        .args(kind)
        .env_remove(UI_LAUNCH_HANDSHAKE_ENV)
        .env_remove(UI_LAUNCH_RECOVERY_PROGRESS_ENV)
        .stdin(process::Stdio::null())
        .stdout(process::Stdio::null())
        .stderr(process::Stdio::null())
        .process_group(0);
    // SAFETY: the hook makes only async-signal-safe syscalls before exec.
    unsafe {
        command.pre_exec(move || {
            // A notice must not outlive the startup it describes, even when
            // that process dies without dismissing it. Darwin has no parent
            // death signal; the notice watches its parent itself instead.
            #[cfg(target_os = "linux")]
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) == -1 {
                return Err(io::Error::last_os_error());
            }
            if libc::getppid() as u32 != parent {
                return Err(io::Error::other("the waiting process has exited"));
            }
            Ok(())
        });
    }
    command.spawn()
}

/// Close the wait notice, if one is showing: the window it stood in for has
/// opened, or startup has ended in another way that explains itself.
pub fn dismiss_startup_wait_notice() {
    if let Some((notice, _lock)) = take_startup_wait_notice() {
        close_startup_wait_notice(notice);
    }
}

/// Lets another launch show its notice once someone has hidden this one's.
pub fn release_hidden_startup_wait_notice() {
    let mut shown = STARTUP_WAIT_NOTICE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if shown
        .as_mut()
        .is_some_and(|(notice, _)| matches!(notice.try_wait(), Ok(Some(_))))
    {
        *shown = None;
    }
}

/// Reap the notice before replacing the window process and its threads.
#[cfg(all(target_os = "macos", feature = "ui"))]
pub fn dismiss_startup_wait_notice_before_exec() {
    if let Some((mut notice, _lock)) = take_startup_wait_notice() {
        let _ = notice.kill();
        let _ = notice.wait();
    }
}

fn take_startup_wait_notice() -> Option<(process::Child, OwnedLock)> {
    STARTUP_WAIT_NOTICE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
}

fn close_startup_wait_notice(mut notice: process::Child) {
    // The notice holds no state. Signal it here and reap it elsewhere, so
    // neither the UI thread nor an exiting launch waits for its teardown.
    let _ = notice.kill();
    let _ = std::thread::Builder::new()
        .name("cagents-startup-notice-reaper".into())
        .spawn(move || {
            let _ = notice.wait();
        });
}

pub fn ui_launch_handshake_requested() -> bool {
    env::var_os(UI_LAUNCH_HANDSHAKE_ENV).as_deref() == Some("1".as_ref())
}

/// Advertise the saved-pane inventory before the final readiness acknowledgement.
/// This is progress only: the launcher must still await `report_ui_startup`.
pub fn report_ui_recovery_progress(saved_chats: usize) -> io::Result<()> {
    static REPORTED: AtomicBool = AtomicBool::new(false);
    if ui_launch_handshake_requested()
        && env::var_os(UI_LAUNCH_RECOVERY_PROGRESS_ENV).as_deref() == Some("1".as_ref())
        && !REPORTED.swap(true, Ordering::AcqRel)
    {
        if saved_chats > crate::upgrade::handoff::MAX_SESSIONS {
            return Err(io::Error::other(
                "saved conversation inventory exceeds the recovery limit",
            ));
        }
        #[cfg(all(target_os = "linux", feature = "ui"))]
        {
            let (startup, changed) = &WINDOW_STARTUP;
            startup
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .saved_chats = Some(saved_chats);
            changed.notify_all();
        }
        write_ui_launch_line(
            &format!("{UI_LAUNCH_RECOVERY_PROGRESS_PREFIX}{saved_chats}"),
            false,
        )?;
    }
    Ok(())
}

static UI_WINDOW_OPENED: AtomicBool = AtomicBool::new(false);
const CUTOVER_READY_TIMEOUT: Duration = Duration::from_secs(30);
#[cfg(all(target_os = "macos", feature = "ui"))]
static UI_RESTORATION_READY: (std::sync::Mutex<bool>, std::sync::Condvar) =
    (std::sync::Mutex::new(false), std::sync::Condvar::new());

#[cfg(all(target_os = "linux", feature = "ui"))]
struct WindowStartup {
    saved_chats: Option<usize>,
    result: Option<String>,
}

#[cfg(all(target_os = "linux", feature = "ui"))]
static WINDOW_STARTUP: (std::sync::Mutex<WindowStartup>, std::sync::Condvar) = (
    std::sync::Mutex::new(WindowStartup {
        saved_chats: None,
        result: None,
    }),
    std::sync::Condvar::new(),
);

/// Records that the UI's main window is on screen. A failure after this ends
/// a running window, not its startup.
pub fn mark_ui_window_opened() {
    UI_WINDOW_OPENED.store(true, Ordering::Release);
}

/// Whether [`mark_ui_window_opened`] ran in this process.
pub fn ui_window_opened() -> bool {
    UI_WINDOW_OPENED.load(Ordering::Acquire)
}

pub fn report_ui_startup(result: &Result<(), String>) -> io::Result<()> {
    report_ui_startup_result(result.as_ref().map(|_| None).map_err(String::as_str), None)
}

#[cfg(feature = "ui")]
pub fn report_ui_startup_failure(
    error: &(dyn std::error::Error + 'static),
    message: &str,
) -> io::Result<()> {
    let device_failure = crate::device::StartupFailure::from_error(error, message);
    report_ui_startup_result(Err(message), device_failure.as_ref())
}

/// The window opened and can be used while individual panes still need attention.
pub fn report_ui_startup_with_pane_notes(notes: &str) -> io::Result<()> {
    report_ui_startup_result(Ok(Some(notes)), None)
}

fn report_ui_startup_result(
    result: Result<Option<&str>, &str>,
    device_failure: Option<&crate::device::StartupFailure>,
) -> io::Result<()> {
    static REPORTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    #[cfg(all(target_os = "linux", feature = "ui"))]
    {
        let (startup, changed) = &WINDOW_STARTUP;
        startup
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .result
            .get_or_insert_with(|| ui_startup_message(result, true));
        changed.notify_all();
    }
    if result.is_ok() {
        #[cfg(all(target_os = "macos", feature = "ui"))]
        {
            let (ready, changed) = &UI_RESTORATION_READY;
            *ready
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
            changed.notify_all();
        }
        crate::diagnostics::record(crate::diagnostics::Event::Ready);
    }
    if ui_launch_handshake_requested() && !REPORTED.swap(true, std::sync::atomic::Ordering::AcqRel)
    {
        let pane_notes = env::var_os(UI_LAUNCH_PANE_NOTES_ENV).as_deref() == Some("1".as_ref());
        let supports_device_failure =
            env::var_os(UI_LAUNCH_DEVICE_FAILURE_ENV).as_deref() == Some("1".as_ref());
        let message = ui_launch_message(
            result,
            pane_notes,
            device_failure.filter(|_| supports_device_failure),
        );
        write_ui_launch_line(&message, true)?;
    }
    Ok(())
}

pub(crate) fn ui_launch_message(
    result: Result<Option<&str>, &str>,
    pane_notes: bool,
    device_failure: Option<&crate::device::StartupFailure>,
) -> String {
    if let Some(json) = device_failure.and_then(|failure| serde_json::to_string(failure).ok())
        && UI_LAUNCH_DEVICE_FAILURE_PREFIX.len() + json.len()
            < crate::control::MAX_UI_LAUNCH_HANDSHAKE_BYTES
    {
        return format!("{UI_LAUNCH_DEVICE_FAILURE_PREFIX}{json}");
    }
    ui_startup_message(result, pane_notes)
}

fn ui_startup_message(result: Result<Option<&str>, &str>, pane_notes: bool) -> String {
    match result {
        Ok(Some(notes)) if pane_notes => {
            format!("{UI_LAUNCH_PANE_NOTES_PREFIX}{notes}").replace('\n', " ")
        }
        Ok(_) => UI_LAUNCH_READY.to_owned(),
        Err(error) => format!("{UI_LAUNCH_ERROR_PREFIX}{error}").replace('\n', " "),
    }
}

fn write_ui_launch_line(message: &str, final_response: bool) -> io::Result<()> {
    #[cfg(all(target_os = "macos", feature = "ui"))]
    if let Some(result) = ui_startup::write_reply(message, final_response) {
        return result;
    }
    let _ = final_response;
    let mut stdout = io::stdout().lock();
    let written = writeln!(stdout, "{message}").and_then(|()| stdout.flush());
    #[cfg(target_os = "linux")]
    if written
        .as_ref()
        .is_err_and(|error| error.kind() == io::ErrorKind::BrokenPipe)
    {
        // A killed updater can leave this window in the middle of restoring
        // its panes. Finish so the successor can verify it over activation.
        return Ok(());
    }
    written
}

pub use crate::runtime_state::{RecoveredPanicScope, recovered_panic_scope};

pub fn install_panic_hook(product: &'static str) {
    install_panic_hook_with_version(product, crate::version());
}

pub fn install_panic_hook_with_version(product: &'static str, version: &'static str) {
    static INSTALLED: AtomicBool = AtomicBool::new(false);
    if INSTALLED.swap(true, Ordering::AcqRel) {
        return;
    }
    if let Some(product) = crate::diagnostics::Product::from_name(product) {
        crate::diagnostics::initialize(product, version);
    }
    crate::diagnostics::record(crate::diagnostics::Event::Startup);
    // The default hook prints a backtrace only when RUST_BACKTRACE asks for
    // one. A local debug capture is the record of a crash that may not
    // happen again, so it gets one unless RUST_BACKTRACE was set either way.
    // Read once, as the standard library reads it.
    let force_backtrace = env::var_os("RUST_BACKTRACE").is_none();
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        let Some(recovered) = crate::runtime_state::begin_panic_report() else {
            return;
        };
        crate::diagnostics::record_panic(recovered, panic);
        // Payloads/backtraces can contain secrets. Only a user-requested local
        // debug capture invokes the raw default hook.
        if crate::diagnostics::local_debug() {
            if force_backtrace {
                // Written whole, in place of the default hook's report, so a
                // panic on another thread cannot land between this message
                // and its backtrace, and no "run with RUST_BACKTRACE" note
                // contradicts it. Symbolized before stderr is locked, so
                // tracing on other threads does not wait for it.
                let thread = std::thread::current();
                let report = format!(
                    "\nthread '{}' {panic}\nstack backtrace:\n{}\n",
                    thread.name().unwrap_or("<unnamed>"),
                    std::backtrace::Backtrace::force_capture(),
                );
                let _ = io::stderr().lock().write_all(report.as_bytes());
            } else {
                previous(panic);
            }
        }
        crate::runtime_state::finish_panic_report();
    }));
}

pub fn report_startup_failure() {
    crate::diagnostics::record(crate::diagnostics::Event::StartupFailed);
}

/// A file a development daemon appends its standard error, and so its tracing
/// and panic output, to. Daemons are spawned with standard error on
/// `/dev/null`; `scripts/run-development --daemon-log PATH` sets this so a
/// development run can read what its daemon did.
pub const DEVELOPMENT_DAEMON_LOG_ENV: &str = "CAGENTS_DEVELOPMENT_DAEMON_LOG";

/// Absolute diagnostic destination inherited by windows descended from the
/// development runner, including through the device-switch CLI.
pub const DEVELOPMENT_UI_LOG_ENV: &str = "CAGENTS_DEVELOPMENT_UI_LOG";

/// Points standard error at [`DEVELOPMENT_DAEMON_LOG_ENV`]'s file when a
/// development build names one, and removes the variable so the daemon's
/// terminals and agents do not inherit it; children that inherit standard
/// error, such as helpers, write to the same file. Production builds ignore
/// the variable. A file that cannot be opened is reported on the original
/// standard error, which a spawned daemon has on `/dev/null`.
///
/// # Safety
/// Call from the single-threaded entry point: this changes the environment.
pub unsafe fn redirect_development_daemon_log() {
    let Some(path) = env::var_os(DEVELOPMENT_DAEMON_LOG_ENV) else {
        return;
    };
    // SAFETY: the caller guarantees that no other thread accesses environment.
    unsafe { env::remove_var(DEVELOPMENT_DAEMON_LOG_ENV) };
    if !IS_DEVELOPMENT {
        return;
    }
    let file = match OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&path)
    {
        Ok(file) => file,
        Err(error) => {
            eprintln!(
                "cagentsd: cannot open daemon log {}: {error}",
                Path::new(&path).display()
            );
            return;
        }
    };
    // SAFETY: both descriptors are open; dup2 replaces descriptor 2 atomically.
    if unsafe { libc::dup2(file.as_raw_fd(), libc::STDERR_FILENO) } < 0 {
        eprintln!(
            "cagentsd: cannot write daemon log: {}",
            io::Error::last_os_error()
        );
    }
}

pub fn install_tracing(_product: &'static str, default_filter: &str) {
    static INSTALLED: AtomicBool = AtomicBool::new(false);
    if INSTALLED.swap(true, Ordering::AcqRel) {
        return;
    }
    install_global_subscriber(default_filter);
}

#[cfg(any(feature = "host", feature = "ui"))]
fn install_global_subscriber(default_filter: &str) {
    use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};
    let enabled = crate::diagnostics::local_debug();
    let writer = tracing_subscriber::fmt::writer::BoxMakeWriter::new(io::stderr);
    #[cfg(feature = "ui")]
    let writer = if crate::diagnostics::ui_trace_log::requested() {
        tracing_subscriber::fmt::writer::BoxMakeWriter::new(|| {
            crate::diagnostics::ui_trace_log::Writer
        })
    } else {
        writer
    };
    let _ = tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default_filter)),
        )
        .with(tracing_subscriber::filter::filter_fn(move |metadata| {
            enabled
                && (!cfg!(all(target_os = "linux", feature = "ui"))
                    || !sensitive_browser_diagnostic(metadata.target(), metadata.level()))
        }))
        .with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(writer),
        )
        .try_init();
}

#[cfg(any(feature = "host", feature = "ui"))]
fn sensitive_browser_diagnostic(target: &str, level: &tracing::Level) -> bool {
    *level >= tracing::Level::INFO
        && ["net", "hyper", "hyper_util", "h2", "zbus", "secret_service"]
            .iter()
            .any(|prefix| {
                target == *prefix
                    || target
                        .strip_prefix(prefix)
                        .is_some_and(|tail| tail.starts_with("::"))
            })
}

#[cfg(not(any(feature = "host", feature = "ui")))]
fn install_global_subscriber(_default_filter: &str) {}

pub fn window_database_path(slot: &str) -> io::Result<PathBuf> {
    validate_window_slot(slot)?;
    let dirs = project_dirs().ok_or_else(|| io::Error::other("data directory unavailable"))?;
    Ok(if slot == PRIMARY_WINDOW {
        dirs.data_dir().join("sessions.sqlite3")
    } else {
        dirs.data_dir()
            .join("windows")
            .join(slot)
            .join("sessions.sqlite3")
    })
}

/// Marks what window `slot` saved as in use from now. A device window holds
/// none of its locks until its device has answered, and the cleanup of closed
/// ones goes by when each was last used.
pub fn mark_window_opening(slot: &str) -> io::Result<()> {
    mark_window_opening_at(&window_database_path(slot)?)
}

pub(crate) fn mark_window_opening_at(database: &Path) -> io::Result<()> {
    let Some(directory) = database.parent() else {
        return Ok(());
    };
    match File::open(directory) {
        Ok(directory) => directory.set_modified(std::time::SystemTime::now()),
        // It has saved nothing yet.
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

pub fn window_database_paths() -> io::Result<Vec<PathBuf>> {
    window_database_paths_at(window_database_path(PRIMARY_WINDOW)?, true)
}

/// The databases of the windows whose data directory is `data`.
#[cfg(feature = "host")]
pub fn window_database_paths_in(data: &Path) -> io::Result<Vec<PathBuf>> {
    window_database_paths_at(data.join("sessions.sqlite3"), true)
}

/// The databases whose terminals and chats belong to this computer's daemon.
#[cfg(feature = "host")]
pub fn local_window_database_paths() -> io::Result<Vec<PathBuf>> {
    window_database_paths_at(window_database_path(PRIMARY_WINDOW)?, false)
}

/// Current local windows may still own panes outside the shared workspace.
#[cfg(feature = "host")]
pub fn running_local_window_database_paths() -> io::Result<Vec<PathBuf>> {
    running_window_slots(&runtime_directory()?)?
        .into_iter()
        .filter(|slot| !slot.starts_with("device-"))
        .map(|slot| window_database_path(&slot))
        .collect()
}

/// The window of this computer that window `scoped` of `device` stands in
/// for, by the name they share: this computer's primary window, or another
/// open now.
#[cfg(feature = "ui")]
pub fn window_beside(device: &str, scoped: &str) -> io::Result<Option<String>> {
    window_beside_in(&runtime_directory()?, device, scoped)
}

#[cfg(feature = "ui")]
fn window_beside_in(runtime: &Path, device: &str, scoped: &str) -> io::Result<Option<String>> {
    let shares_name = |slot: &String| crate::device::scoped_window_slot(device, slot) == scoped;
    let primary = PRIMARY_WINDOW.to_owned();
    if shares_name(&primary) {
        return Ok(Some(primary));
    }
    Ok(running_window_slots(runtime)?
        .into_iter()
        .filter(|slot| !slot.starts_with("device-"))
        .find(shares_name))
}

fn window_database_paths_at(primary: PathBuf, include_devices: bool) -> io::Result<Vec<PathBuf>> {
    // Old inactive snapshots are retained for ordinary reopening/migration.
    // Bound enumeration before allocating paths or opening SQLite stores.
    const MAX_STORES: usize = 1024;
    const MAX_ENTRIES: usize = 8192;
    let mut paths = vec![primary.clone()];
    let windows = primary.parent().unwrap().join("windows");
    match fs::read_dir(windows) {
        Ok(entries) => {
            for (index, entry) in entries.enumerate() {
                if index >= MAX_ENTRIES {
                    return Err(io::Error::other(
                        "Saved window enumeration exceeds its bounded entry limit",
                    ));
                }
                let entry = entry?;
                if entry.file_type()?.is_dir()
                    && let Some(slot) = entry.file_name().to_str()
                    && validate_window_slot(slot).is_ok()
                    && (include_devices || !slot.starts_with("device-"))
                {
                    let path = entry.path().join("sessions.sqlite3");
                    match fs::symlink_metadata(&path) {
                        Ok(metadata) if metadata.is_file() || metadata.file_type().is_symlink() => {
                            if paths.len() >= MAX_STORES {
                                return Err(io::Error::other(
                                    "Saved window inventory exceeds its bounded store limit",
                                ));
                            }
                            // Include symlinks so the NOFOLLOW reader reports
                            // a refusal instead of silently omitting a store.
                            paths.push(path);
                        }
                        Ok(_) => {
                            return Err(io::Error::other(
                                "Saved window store is not a regular database file",
                            ));
                        }
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                        Err(error) => return Err(error),
                    }
                }
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    paths.sort();
    Ok(paths)
}

/// Whether window `slot` is open, or opening, or closed with its process
/// still finishing.
pub fn window_running(slot: &str) -> io::Result<bool> {
    Ok(running_window_slots(&runtime_directory()?)?
        .iter()
        .any(|running| running == slot))
}

fn running_window_slots(runtime: &Path) -> io::Result<Vec<String>> {
    require_owned_runtime_directory(runtime)?;
    let prefix = format!("{APPLICATION_LOCK_FILE}.");
    let mut slots = Vec::new();
    for entry in fs::read_dir(runtime)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(slot) = name.to_str().and_then(|name| name.strip_prefix(&prefix)) else {
            continue;
        };
        if slot == "update" || validate_window_slot(slot).is_err() {
            continue;
        }
        if exclusive_lock_is_held(&open_owned_lock(&entry.path())?)? {
            slots.push(slot.to_owned());
        }
    }
    slots.sort();
    Ok(slots)
}

/// A shared launch fence prevents a reviewed handoff from committing while a
/// public launcher authenticates and restores the surviving window's daemon.
/// Like a window, it waits out a daemon admission and refuses an update.
pub(crate) fn recovery_launch_fence() -> io::Result<OwnedLock> {
    daemon_admission::shared_launch_fence(
        &runtime_directory()?,
        daemon_admission::admission_wait_timeout(),
        &mut |_| {},
    )
}

static EDITOR_PROTECTION_READY: OnceLock<OwnedLock> = OnceLock::new();

fn editor_ready_path(runtime: &Path, pid: u32) -> PathBuf {
    let product = if IS_DEVELOPMENT {
        "ceditor-development"
    } else {
        "ceditor"
    };
    runtime.join(format!("{product}.worktrees-ready.{pid}"))
}

/// A shared launch fence for operations that must exclude an update or daemon
/// admission and report contention immediately.
#[doc(hidden)]
pub fn try_shared_launch_fence() -> io::Result<OwnedLock> {
    daemon_admission::shared_launch_fence(&runtime_directory()?, Duration::ZERO, &mut |_| {})
}

pub(crate) fn standalone_editor_protection_ready() -> io::Result<()> {
    let _launch = try_shared_launch_fence()?;
    if EDITOR_PROTECTION_READY.get().is_none() {
        let lock = owned_lock(
            &editor_ready_path(&runtime_directory()?, process::id()),
            libc::LOCK_EX | libc::LOCK_NB,
        )?;
        EDITOR_PROTECTION_READY
            .set(lock)
            .map_err(|_| io::Error::other("editor protection already initialized"))?;
    }
    Ok(())
}

/// An older independent editor has no interpretable directory inventory.
/// Preserve all candidates while any local editor cannot prove readiness.
/// Never inspect its buffers, environment, cwd or command arguments.
#[cfg(feature = "host")]
pub(crate) fn verified_running_editors() -> io::Result<Vec<VerifiedWindow>> {
    verified_editors_in(&runtime_directory()?, Path::new("/proc"))
}

/// Whether an executable path names the shipped independent editor. Linux
/// marks one whose image was replaced as ` (deleted)`.
fn is_editor(executable: &Path) -> bool {
    matches!(
        executable.file_name().and_then(|name| name.to_str()),
        Some(
            "ceditor"
                | "ceditor (deleted)"
                | "ceditor-development"
                | "ceditor-development (deleted)"
        )
    )
}

pub(crate) fn editor_executable(
    process: &Path,
    executable: io::Result<PathBuf>,
) -> io::Result<Option<PathBuf>> {
    match executable {
        Ok(executable) => Ok(is_editor(&executable).then_some(executable)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            // Shipped ceditor keeps its executable-derived main-thread comm;
            // unlike cagents-ui, it never marks itself with a different name.
            // Linux truncates this name to 15 bytes. This fallback identifies
            // an opaque old editor without treating every hardened desktop
            // process as editor ownership. Custom-renamed binaries are outside
            // the same installed-product identity policy as the exe census.
            let name = match crate::process::stat::read_lossy(process.join("comm")) {
                Ok(name) => name,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return match process.metadata() {
                        Err(gone) if gone.kind() == io::ErrorKind::NotFound => Ok(None),
                        Err(error) => Err(error),
                        Ok(_) => Err(error),
                    };
                }
                Err(error) => return Err(error),
            };
            if matches!(name.trim_end(), "ceditor" | "ceditor-develop") {
                Err(io::Error::other(
                    "opaque independent editor ownership cannot be authenticated",
                ))
            } else {
                Ok(None)
            }
        }
        Err(error) => Err(error),
    }
}

#[cfg(all(target_os = "linux", any(feature = "host", test)))]
fn verified_editors_in(runtime: &Path, proc_root: &Path) -> io::Result<Vec<VerifiedWindow>> {
    let mut editors = Vec::new();
    for entry in fs::read_dir(proc_root)? {
        let entry = entry?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let process = entry.path();
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if metadata.uid() != current_uid() {
            continue;
        }
        let Some(executable) = editor_executable(&process, fs::read_link(process.join("exe")))?
        else {
            continue;
        };
        let (lease_path, lease, expected) = open_editor_lease(runtime, pid)?;
        if !process_owns_slot(&process, pid, &expected)? {
            return Err(io::Error::other(
                "independent editor protection cannot be authenticated",
            ));
        }
        let editor = VerifiedWindow {
            executable,
            process: PinnedProcess::open(pid)?,
            pid,
            lease,
            lease_path,
        };
        if !editor.still_owns_lease()? {
            return Err(io::Error::other("independent editor ownership changed"));
        }
        editors.push(editor);
    }
    Ok(editors)
}

/// Darwin has no `/proc` to walk. Its census is every process the user runs,
/// each pinned before its executable and descriptors are read, so a reused pid
/// is never taken for an editor. Ownership is the pinned process holding its
/// exact ready lease open, as [`owns_lease`] proves on Darwin.
#[cfg(all(target_os = "macos", feature = "host"))]
fn verified_editors_in(runtime: &Path, _proc_root: &Path) -> io::Result<Vec<VerifiedWindow>> {
    let gone = |error: &io::Error| error.kind() == io::ErrorKind::NotFound;
    let mut editors = Vec::new();
    for pid in crate::process::table::list(current_uid())? {
        let process = match PinnedProcess::open(pid) {
            Ok(process) => process,
            Err(error) if gone(&error) || error.kind() == io::ErrorKind::InvalidInput => continue,
            Err(error) => return Err(error),
        };
        let executable = match process.uid().and_then(|uid| {
            if uid == current_uid() {
                process.executable().map(Some)
            } else {
                Ok(None)
            }
        }) {
            Ok(Some(executable)) if is_editor(&executable) => executable,
            Ok(_) => continue,
            Err(error) if gone(&error) => continue,
            Err(error) => return Err(error),
        };
        let (lease_path, lease, expected) = open_editor_lease(runtime, pid)?;
        if !owns_lease(Path::new("/proc"), &process, &lease, &expected)? {
            return Err(io::Error::other(
                "independent editor protection cannot be authenticated",
            ));
        }
        let editor = VerifiedWindow {
            executable,
            process,
            pid,
            lease,
            lease_path,
        };
        if !editor.still_owns_lease()? {
            return Err(io::Error::other("independent editor ownership changed"));
        }
        editors.push(editor);
    }
    Ok(editors)
}

/// Opens the ready lease an editor process must hold, refusing one that is
/// missing or is not a private regular file with a single name.
#[cfg(any(feature = "host", all(test, target_os = "linux")))]
fn open_editor_lease(runtime: &Path, pid: u32) -> io::Result<(PathBuf, File, fs::Metadata)> {
    let lease_path = editor_ready_path(runtime, pid);
    let lease = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&lease_path)
        .map_err(|_| {
            io::Error::other("close older or unready independent editors before removing worktrees")
        })?;
    let expected = lease.metadata()?;
    if !expected.is_file() || expected.uid() != current_uid() || expected.nlink() != 1 {
        return Err(io::Error::other(
            "independent editor protection cannot be authenticated",
        ));
    }
    Ok((lease_path, lease, expected))
}

pub(crate) fn window_is_initialized() -> bool {
    WINDOW_SLOT.get().is_some()
}

pub(crate) fn window_protection_ready() -> io::Result<OwnedLock> {
    owned_lock(
        &runtime_directory()?.join(format!("{}.worktrees-ready", slot_lock_name(window_slot()))),
        libc::LOCK_EX | libc::LOCK_NB,
    )
}

/// Blocks new windows while automatic cleanup authenticates existing owners.
/// Windows launched meanwhile wait for it rather than report an update, and
/// this daemon goes on accepting work.
#[cfg(feature = "host")]
pub(crate) fn worktree_mutation_launch_fence() -> io::Result<daemon_admission::WorktreeFence> {
    daemon_admission::WorktreeFence::acquire()
}

pub struct VerifiedWindow {
    pub executable: PathBuf,
    process: PinnedProcess,
    pid: u32,
    lease: File,
    lease_path: PathBuf,
}

impl VerifiedWindow {
    #[cfg(feature = "host")]
    pub(crate) fn protects_worktrees(&self) -> io::Result<bool> {
        let name = self
            .lease_path
            .file_name()
            .ok_or_else(|| io::Error::other("window lease has no name"))?
            .to_string_lossy();
        let marker = self
            .lease_path
            .with_file_name(format!("{name}.worktrees-ready"));
        let metadata = match fs::symlink_metadata(&marker) {
            Ok(metadata) if metadata.is_file() && metadata.uid() == current_uid() => metadata,
            Ok(_) => return Ok(false),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        let marker = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&marker)
        {
            Ok(marker) => marker,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        Ok(self.still_owns_lease()?
            && owns_lease(Path::new("/proc"), &self.process, &marker, &metadata)?)
    }

    /// The name of the device this window shows; `None` for a window that
    /// shows this computer.
    #[cfg(feature = "host")]
    pub(crate) fn device(&self) -> Option<String> {
        device_shown_by(&self.lease_path)
    }

    #[cfg(any(feature = "host", test))]
    pub fn pid(&self) -> u32 {
        self.pid
    }
    pub fn still_owns_lease(&self) -> io::Result<bool> {
        let expected = self.lease.metadata()?;
        let actual = fs::symlink_metadata(&self.lease_path)?;
        Ok(actual.is_file()
            && actual.dev() == expected.dev()
            && actual.ino() == expected.ino()
            && self.is_alive()
            && owns_lease(Path::new("/proc"), &self.process, &self.lease, &expected)?
            && self.process.executable()? == self.executable)
    }

    fn is_alive(&self) -> bool {
        matches!(self.process.exited(), Ok(false))
    }

    /// Signal exactly the pinned process; a reused PID is never addressed.
    /// False means it had already exited.
    fn signal(&self, signal: libc::c_int) -> io::Result<bool> {
        self.process.signal(signal)
    }

    /// Whether the pinned process exited within `timeout`. The kernel closes
    /// its descriptors, and so releases its slot flock, before the pin
    /// reports the exit.
    fn wait_exit(&self, timeout: Duration) -> io::Result<bool> {
        self.process.wait_for_exit(timeout)
    }
}

/// The device shown by the window that holds the lease at `lease`, from the
/// identity file it wrote beside it.
#[cfg(any(feature = "host", test))]
fn device_shown_by(lease: &Path) -> Option<String> {
    let slot = lease
        .file_name()?
        .to_str()?
        .strip_prefix(APPLICATION_LOCK_FILE)?
        .strip_prefix('.')?;
    if !slot.starts_with("device-") {
        return None;
    }
    let identity = lease.with_file_name(device_identity_file_name(slot));
    let mut name = String::new();
    let read = crate::secure_file::open_existing_private_file_readonly(&identity)
        .and_then(|file| file.take(64).read_to_string(&mut name));
    Some(match read {
        Ok(_) if !name.is_empty() => name,
        _ => "another computer".into(),
    })
}

/// Whether `process` holds the exclusive flock on the lease `lease` opened,
/// whose identity is `expected`.
///
/// Linux reads the exact lock from the process's descriptor fdinfo. Darwin
/// never names a flock's holder, so it accepts the pinned same-user process
/// holding that exact inode open while the lease is held. A window holds its
/// lease open for its whole life, and the pin rules out a reused pid.
#[cfg(target_os = "linux")]
fn owns_lease(
    proc_root: &Path,
    process: &PinnedProcess,
    _lease: &File,
    expected: &fs::Metadata,
) -> io::Result<bool> {
    let pid = process.pid();
    process_owns_slot(&proc_root.join(pid.to_string()), pid, expected)
}

/// Darwin's proof names less than Linux's: the process holds the lease's
/// inode open while some open file description holds an exclusive lock on it.
/// It cannot tell which description holds the lock, so another process of
/// this user holding the lease open beside its owner passes too. Any failure
/// to list or read the process refuses the proof.
#[cfg(target_os = "macos")]
fn owns_lease(
    _proc_root: &Path,
    process: &PinnedProcess,
    lease: &File,
    expected: &fs::Metadata,
) -> io::Result<bool> {
    Ok(process.uid()? == current_uid()
        && process.holds_open(expected)?
        && !lease_released(lease, expected)?)
}

/// Contention alone is not ownership: require the exact exclusive flock in the
/// process's fdinfo, then pin its lifetime before trusting its executable.
/// The caller must hold the update launch fence throughout use of this proof.
/// Holding it shared, as a launcher does, admits windows that other launches
/// are starting; this waits for each to take its slot and authenticates it.
pub(crate) fn verified_running_windows() -> io::Result<Vec<VerifiedWindow>> {
    verified_windows_in(&runtime_directory()?, Path::new("/proc"))
}

/// For a caller holding the exclusive admission fence, which no window can
/// be starting behind: contention on the application lock is refused at once.
#[cfg(feature = "host")]
pub(crate) fn verified_admitted_windows() -> io::Result<Vec<VerifiedWindow>> {
    verified_windows_within(&runtime_directory()?, Path::new("/proc"), Duration::ZERO)
}

/// A staged installer itself holds the shared legacy fence. Its validated
/// exclusive launch guard already rules out a legacy exclusive UI owner.
pub(crate) fn verified_staged_windows() -> io::Result<Vec<VerifiedWindow>> {
    validate_stage_guard()?;
    verified_window_lease_owners_in(&runtime_directory()?, Path::new("/proc"))
}

/// A candidate whose exact daemon already owns the runtime may reopen while an
/// older coordinator retains its shared legacy fence. Keep legacy exclusive UI
/// owners excluded, and authenticate every modern window before routing.
/// The caller must hold the launch fence and retain the returned legacy guard.
pub(crate) fn verified_windows_for_daemon(
    executable: &Path,
) -> io::Result<(Vec<VerifiedWindow>, OwnedLock)> {
    let runtime = runtime_directory()?;
    let legacy = share_application_lock(&runtime)?;
    let windows = verified_window_lease_owners_in(&runtime, Path::new("/proc"))?;
    if crate::daemon::running_executable()
        .map_err(io::Error::other)?
        .as_deref()
        != Some(executable)
    {
        return Err(io::Error::other(
            "candidate daemon ownership changed while checking windows",
        ));
    }
    Ok((windows, legacy))
}

/// How long a check for running windows waits for a holder of the
/// application lock that has no window lease yet to become a window, or to
/// let go. A window that another launch is starting holds it for the few
/// milliseconds before it takes its slot.
const UNLEASED_OWNER_PATIENCE: Duration = Duration::from_secs(2);
const UNLEASED_OWNER_POLL: Duration = Duration::from_millis(25);
/// How long a launcher waits for a peer's lock probe to finish.
pub(crate) const PEER_PROBE_ALLOWANCE: Duration = Duration::from_millis(250);
pub(crate) const PEER_PROBE_POLL: Duration = Duration::from_millis(5);
/// How long a starting window gives another process to say that it isn't a
/// legacy UI. One started at the same moment names itself first thing in
/// `main`, which can take a while on a busy computer. The window shares the
/// application lock meanwhile, so this stays below [`UNLEASED_OWNER_PATIENCE`].
const PEER_NAMING_PATIENCE: Duration = Duration::from_secs(1);
const OLDER_WINDOW_RUNNING: &str = "an older cagents window is running; close it and try again";

fn verified_windows_in(runtime: &Path, proc_root: &Path) -> io::Result<Vec<VerifiedWindow>> {
    verified_windows_within(runtime, proc_root, UNLEASED_OWNER_PATIENCE)
}

/// Only an exclusive probe proves that no process holds the application lock
/// without a window lease, but contention alone is not a legacy UI. Modern
/// code shares that lock: a window from before it takes its slot until it
/// closes, an older coordinator until its reopened window handshakes, and a
/// launcher checking a candidate daemon's windows. So contention waits, up to
/// `patience`, for its holder either to take a slot, which is then
/// authenticated like any window, or to let go (#2979).
fn verified_windows_within(
    runtime: &Path,
    proc_root: &Path,
    patience: Duration,
) -> io::Result<Vec<VerifiedWindow>> {
    let path = runtime.join(APPLICATION_LOCK_FILE);
    let probe = |operation| match owned_lock(&path, operation | libc::LOCK_NB) {
        Ok(_probe) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(false),
        Err(error) => Err(io::Error::new(
            error.kind(),
            format!("cannot check for an older cagents window: {error}"),
        )),
    };
    let started = std::time::Instant::now();
    let mut exclusive_since = None;
    loop {
        let owners = verified_window_lease_owners_in(runtime, proc_root)?;
        if !owners.is_empty() {
            return Ok(owners);
        }
        // A legacy exclusive owner cannot be interpreted as absence. Stage-only
        // callers use their authenticated inherited guard instead of this probe.
        if probe(libc::LOCK_EX)? {
            return Ok(owners);
        }
        // Only a legacy UI holds the lock exclusively for longer than a peer's
        // probe; anything else still holding it shared is still opening.
        let now = std::time::Instant::now();
        let exclusive = !probe(libc::LOCK_SH)?;
        exclusive_since = exclusive.then(|| exclusive_since.unwrap_or(now));
        let legacy =
            exclusive_since.is_some_and(|since| now.duration_since(since) >= PEER_PROBE_ALLOWANCE);
        let remaining = patience.saturating_sub(now.duration_since(started));
        if legacy || remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                // An exclusive holder first seen as the wait ends is most
                // likely a peer's probe; without a wait, none can be.
                if legacy || (exclusive && patience.is_zero()) {
                    OLDER_WINDOW_RUNNING
                } else {
                    "another cagents window is still opening; try again in a moment"
                },
            ));
        }
        std::thread::sleep(UNLEASED_OWNER_POLL.min(remaining));
    }
}

/// Share the application lock, as every modern holder does. A peer's probe
/// for legacy owners holds it exclusively for a moment; wait that out rather
/// than fail, while a legacy UI's lifelong exclusive lease still refuses.
fn share_application_lock(runtime: &Path) -> io::Result<OwnedLock> {
    share_application_lock_within(runtime, PEER_PROBE_ALLOWANCE)
}

fn share_application_lock_within(runtime: &Path, allowance: Duration) -> io::Result<OwnedLock> {
    let path = runtime.join(APPLICATION_LOCK_FILE);
    let deadline = std::time::Instant::now() + allowance;
    loop {
        match owned_lock(&path, libc::LOCK_SH | libc::LOCK_NB) {
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock
                    && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(PEER_PROBE_POLL);
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                return Err(io::Error::new(error.kind(), OLDER_WINDOW_RUNNING));
            }
            result => return result,
        }
    }
}

fn verified_window_lease_owners_in(
    runtime: &Path,
    proc_root: &Path,
) -> io::Result<Vec<VerifiedWindow>> {
    let mut owners = Vec::new();
    for slot in running_window_slots(runtime)? {
        if let Some(owner) =
            verified_window_lease_owner(&runtime.join(slot_lock_name(&slot)), proc_root, &slot)?
        {
            owners.push(owner);
        }
    }
    Ok(owners)
}

fn verified_window_lease_owner(
    lease_path: &Path,
    proc_root: &Path,
    slot: &str,
) -> io::Result<Option<VerifiedWindow>> {
    let lock = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(lease_path)?;
    let expected = lock.metadata()?;
    if !expected.is_file() || expected.uid() != current_uid() || expected.nlink() != 1 {
        return Err(io::Error::other("invalid live window lease"));
    }
    // /proc/locks is only an index into processes; fdinfo below proves
    // ownership. Avoid scanning every descriptor of every agent per window.
    // Btrfs subvolume st_dev can differ from the superblock device printed
    // in /proc/locks. Index by inode, then disambiguate using the actual
    // locked descriptor's stat device and inode, not a mere open descriptor.
    // The index can miss a held lock under churn, so the owner the window
    // recorded in its lease is a candidate too.
    let owner = daemon_admission::recorded_owner(&lock);
    let recorded: Vec<u32> = owner
        .iter()
        .map(daemon_admission::RecordedOwner::pid)
        .collect();
    let mut matches = crate::flock::proven_owners(proc_root, &expected, &recorded, |pid| {
        // A candidate that exits or hides its descriptors mid-proof, as a
        // stale recorded pid may, is simply not the owner.
        let process = match PinnedProcess::open(pid) {
            Ok(process) => process,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        #[cfg(target_os = "linux")]
        if !fs::metadata(proc_root.join(pid.to_string()))
            .is_ok_and(|metadata| metadata.uid() == current_uid())
        {
            return Ok(None);
        }
        // Darwin has no lock index, so the recorded owner is the only
        // candidate, and only the very process it names can prove it.
        #[cfg(target_os = "macos")]
        if !owner
            .as_ref()
            .is_some_and(|owner| owner.names(&process).unwrap_or(false))
        {
            return Ok(None);
        }
        if !owns_lease(proc_root, &process, &lock, &expected).unwrap_or(false) {
            return Ok(None);
        }
        let verified = VerifiedWindow {
            executable: process.executable()?,
            process,
            pid,
            lease: lock.try_clone()?,
            lease_path: lease_path.to_owned(),
        };
        if !verified.still_owns_lease()? {
            return Err(io::Error::other(
                "window ownership changed during verification",
            ));
        }
        Ok(Some(verified))
    })?;
    // A window that closed after the slots were listed is not live.
    if matches.is_empty() && lease_released(&lock, &expected)? {
        return Ok(None);
    }
    if matches.len() != 1 {
        return Err(io::Error::other(format!(
            "cannot authenticate live window {slot}: {} verified lease owners",
            matches.len()
        )));
    }
    Ok(matches.pop())
}

/// Whether nobody holds the exclusive lease `lock` opened, probed through a separate
/// open of that same inode: a duplicate would share the open file description
/// and could change a lock already held through it, and the path may since
/// name another file.
fn lease_released(lock: &File, expected: &fs::Metadata) -> io::Result<bool> {
    let probe = crate::descriptor::reopen(lock, libc::O_NONBLOCK)?;
    let probed = probe.metadata()?;
    if probed.dev() != expected.dev() || probed.ino() != expected.ino() {
        return Err(io::Error::other("window lease changed during verification"));
    }
    exclusive_lock_is_held(&probe).map(|held| !held)
}

/// Opens saved window `slot` in its own process, using the same installed UI
/// executable.
pub fn launch_window(slot: &str) -> io::Result<()> {
    let executable = crate::companion::Product::Ui.beside_current()?;
    launch_window_at(
        &executable,
        slot,
        WindowRestorePolicy::Ordinary,
        #[cfg(target_os = "linux")]
        None,
    )
    .map(|_| ())
}

fn device_reconnect_lock_path(slot: &str) -> io::Result<PathBuf> {
    validate_window_slot(slot)?;
    Ok(runtime_directory()?.join(device_reconnect_lock_name(slot)))
}

/// Claims the screen that explains why device window `slot` did not open,
/// or `None` when one already does.
pub fn hold_device_reconnect(slot: &str) -> io::Result<Option<OwnedLock>> {
    let path = device_reconnect_lock_path(slot)?;
    // `device_reconnect_showing` and the cleanup of closed windows hold the
    // lock for an instant to look; a screen holds it for as long as it shows.
    for attempt in 0..5 {
        match owned_lock(&path, libc::LOCK_EX | libc::LOCK_NB) {
            Ok(lock) => return Ok(Some(lock)),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                if attempt < 4 {
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

/// Whether a screen explains why device window `slot` did not open, so that
/// opening it again waits for that screen's own Try again.
pub fn device_reconnect_showing(slot: &str) -> bool {
    device_reconnect_lock_path(slot)
        .and_then(|path| owned_lock(&path, libc::LOCK_SH | libc::LOCK_NB))
        .is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock)
}

/// Asks the screen that explains why device window `slot` did not open to
/// come forward. `false` when none takes it.
pub fn activate_device_reconnect(slot: &str) -> io::Result<bool> {
    validate_window_slot(slot)?;
    let token = env::var("XDG_ACTIVATION_TOKEN").ok();
    activate_device_reconnect_in(&runtime_directory()?, slot, token.as_deref())
}

fn activate_device_reconnect_in(
    runtime: &Path,
    slot: &str,
    token: Option<&str>,
) -> io::Result<bool> {
    activate_socket_with_token(runtime, device_reconnect_socket_name(slot), token)
}

/// Opens saved window `slot` of `device` with this computer's UI. A start
/// that fails is returned, not shown in a startup dialog: the caller explains
/// it. An open window is brought forward instead.
pub fn launch_device_window(device: &str, slot: &str) -> io::Result<()> {
    crate::device::validate_name(device)?;
    validate_window_slot(slot)?;
    let executable = crate::companion::Product::Ui.beside_current()?;
    let mut command = process::Command::new(executable);
    command.args([
        "--device",
        device,
        "--device-window-scoped",
        "--window",
        slot,
        CALLER_REPORTS_STARTUP_FAILURE_ARGUMENT,
    ]);
    match crate::control::spawn_ui_process(&mut command) {
        Ok(_) => Ok(()),
        Err(error) if error.to_string() == ApplicationLeaseError::AlreadyRunning.to_string() => {
            if activate_window(slot)? {
                Ok(())
            } else {
                Err(io::Error::other(
                    "That window is still closing. Try again in a moment.",
                ))
            }
        }
        Err(error) => Err(error),
    }
}

/// Session ids belong to a daemon/device namespace. Never resolve a local
/// coordination link against a different device's saved window.
pub fn window_matches_selected_device(slot: &str) -> io::Result<bool> {
    match (crate::device::selected(), slot.starts_with("device-")) {
        (None, device_slot) => Ok(!device_slot),
        (Some(_), false) => Ok(false),
        (Some(selected), true) => {
            let mut identity = match owned_lock(
                &runtime_directory()?.join(format!("{ACTIVATION_SOCKET_FILE}.{slot}.device")),
                libc::LOCK_SH,
            ) {
                Ok(identity) => identity,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
                Err(error) => return Err(error),
            };
            let mut name = String::new();
            identity.file_mut().take(64).read_to_string(&mut name)?;
            Ok(name == selected.name)
        }
    }
}

fn window_device_identity(
    runtime: &Path,
    slot: &str,
    devices: &[crate::device::Device],
) -> io::Result<Option<String>> {
    if !slot.starts_with("device-") {
        return Ok(None);
    }
    let mut identity = owned_lock(
        &runtime.join(format!("{ACTIVATION_SOCKET_FILE}.{slot}.device")),
        libc::LOCK_SH,
    )?;
    let mut name = String::new();
    identity.file_mut().take(64).read_to_string(&mut name)?;
    if !devices.iter().any(|device| device.name == name) {
        return Err(io::Error::other(format!(
            "device profile for window {slot} is unavailable"
        )));
    }
    Ok(Some(name))
}

fn launch_window_at(
    executable: &Path,
    slot: &str,
    restore_policy: WindowRestorePolicy,
    #[cfg(target_os = "linux")] display: Option<&WindowDisplay>,
) -> io::Result<Option<String>> {
    let device_name = window_device_identity(&runtime_directory()?, slot, &crate::device::list()?)?;
    launch_window_at_with_device(
        executable,
        slot,
        restore_policy,
        device_name.as_deref(),
        #[cfg(target_os = "linux")]
        display,
    )
}

fn launch_window_at_with_device(
    executable: &Path,
    slot: &str,
    restore_policy: WindowRestorePolicy,
    device_name: Option<&str>,
    #[cfg(target_os = "linux")] display: Option<&WindowDisplay>,
) -> io::Result<Option<String>> {
    validate_window_slot(slot)?;
    let mut command = process::Command::new(executable);
    #[cfg(target_os = "linux")]
    if let Some(display) = display {
        display.for_relaunch(&mut command);
    }
    if restore_policy == WindowRestorePolicy::ExistingOnly {
        command.arg(RESTORE_EXISTING_ONLY_ARGUMENT);
    }
    if let Some(name) = device_name {
        command.args(["--device", name, "--device-window-scoped"]);
    }
    command.args(["--window", slot]);
    crate::control::spawn_ui_process(&mut command)
}

#[derive(Debug, Error)]
pub enum ApplicationLeaseError {
    #[error("XDG_RUNTIME_DIR is not set to an absolute path")]
    MissingRuntimeDirectory,
    #[error("runtime path {path:?} is not an owned directory")]
    UnsafeRuntimeDirectory { path: PathBuf },
    #[error("application lock path {path:?} is not an owned regular file")]
    UnsafeLockPath { path: PathBuf },
    #[error("another cagents UI is already using the shared session store")]
    AlreadyRunning,
    #[error(
        "installed peer UI at {path:?} predates the shared-session lease; upgrade that package first"
    )]
    IncompatiblePeerPackage { path: PathBuf },
    #[error("failed to acquire cagents application lock: {0}")]
    Io(#[from] io::Error),
}

/// Exclusive process lease protecting this instance's durable session store.
pub struct ApplicationLease {
    _lock: File,
}

impl Drop for ApplicationLease {
    fn drop(&mut self) {
        // A concurrently forked child can retain this description until exec.
        // SAFETY: the lease owns the live locked descriptor throughout Drop.
        let _ = unsafe { libc::flock(self._lock.as_raw_fd(), libc::LOCK_UN) };
    }
}

/// Whether a window's lease can't be had because another program has it.
#[cfg(feature = "ui")]
pub fn is_already_running(error: &io::Error) -> bool {
    error
        .get_ref()
        .and_then(|error| error.downcast_ref::<ApplicationLeaseError>())
        .is_some_and(|error| matches!(error, ApplicationLeaseError::AlreadyRunning))
}

impl ApplicationLease {
    pub fn acquire() -> Result<Self, ApplicationLeaseError> {
        if !IS_DEVELOPMENT {
            let peer_directory = Path::new(PEER_PACKAGE_DIRECTORY);
            if peer_ui_predates_lease(peer_directory) {
                return Err(ApplicationLeaseError::IncompatiblePeerPackage {
                    path: peer_directory.join("cagents-ui"),
                });
            }
        }
        mark_lease_capable_process()?;
        let runtime_directory = runtime_base()
            .map_err(ApplicationLeaseError::Io)?
            .ok_or(ApplicationLeaseError::MissingRuntimeDirectory)?;
        let lease = Self::acquire_in(&runtime_directory)?;
        if !IS_DEVELOPMENT && legacy_ui_process_running(Path::new("/proc"), PEER_NAMING_PATIENCE)? {
            return Err(ApplicationLeaseError::AlreadyRunning);
        }
        Ok(lease)
    }

    fn acquire_in(runtime_directory: &Path) -> Result<Self, ApplicationLeaseError> {
        let metadata =
            fs::symlink_metadata(runtime_directory).map_err(ApplicationLeaseError::Io)?;
        if !metadata.is_dir() || metadata.uid() != current_uid() {
            return Err(ApplicationLeaseError::UnsafeRuntimeDirectory {
                path: runtime_directory.to_path_buf(),
            });
        }

        let lock_path = runtime_directory.join(APPLICATION_LOCK_FILE);
        let lock = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .mode(PRIVATE_FILE_MODE)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&lock_path)?;
        let metadata = lock.metadata()?;
        if !metadata.is_file() || metadata.uid() != current_uid() {
            return Err(ApplicationLeaseError::UnsafeLockPath { path: lock_path });
        }
        lock.set_permissions(fs::Permissions::from_mode(PRIVATE_FILE_MODE))?;
        // SAFETY: flock receives a live file descriptor and no pointer data.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::WouldBlock {
                return Err(ApplicationLeaseError::AlreadyRunning);
            }
            return Err(ApplicationLeaseError::Io(error));
        }

        Ok(Self { _lock: lock })
    }
}

/// A later `cagents ui` invocation asking the running window to come forward.
#[cfg(feature = "ui")]
#[derive(Debug, Clone)]
pub struct UiActivation {
    pub token: Option<String>,
    pub session: Option<crate::model::TerminalId>,
    /// A clicked notice of the device this window works with.
    pub notice: Option<uuid::Uuid>,
    pub update: Option<UiUpdateRequest>,
    /// The window that a switch to this one left open.
    pub held: Option<HeldWindowNotice>,
}

/// A window that a switch to another one couldn't close yet.
#[cfg(feature = "ui")]
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HeldWindow {
    pub slot: String,
    /// The saved name of the device it works on, or `None` for this computer.
    pub device: Option<String>,
    /// What it waits for, in the person's terms.
    pub reason: String,
}

/// What a [`HeldWindow`] told the window that was switched to. It holds for as
/// long as the held window keeps the connection open, so it ends with that
/// window however that goes.
#[cfg(feature = "ui")]
#[derive(Debug, Clone)]
pub struct HeldWindowNotice {
    pub window: HeldWindow,
    connection: Arc<UnixStream>,
}

#[cfg(feature = "ui")]
impl HeldWindowNotice {
    pub fn new(window: HeldWindow, connection: UnixStream) -> Self {
        Self {
            window,
            connection: Arc::new(connection),
        }
    }

    pub fn is(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.connection, &other.connection)
    }

    /// Returns once the window is closed or no longer waits to be, or when
    /// that can't be followed.
    pub async fn settled(&self) {
        use tokio::io::AsyncReadExt as _;
        let connection = self.connection.try_clone().and_then(|connection| {
            connection.set_nonblocking(true)?;
            tokio::net::UnixStream::from_std(connection)
        });
        match connection {
            // Nothing more is said on it: it only ends.
            Ok(mut connection) => while matches!(connection.read(&mut [0; 16]).await, Ok(1..)) {},
            Err(error) => {
                tracing::warn!(%error, "could not follow the window a switch left open");
            }
        }
    }
}

/// Keeps a [`HeldWindow`]'s notice standing in the window switched to until
/// it is dropped.
#[cfg(feature = "ui")]
#[derive(Debug)]
pub struct HeldWindowReport {
    _connection: UnixStream,
}

#[cfg(feature = "ui")]
impl HeldWindowReport {
    pub fn new(connection: UnixStream) -> Self {
        Self {
            _connection: connection,
        }
    }
}

/// Tells window `slot` that a switch to it left `held` open. `None` when no
/// window took it: it has closed, or is from a version that doesn't know this.
#[cfg(feature = "ui")]
pub fn report_held_window(slot: &str, held: &HeldWindow) -> io::Result<Option<HeldWindowReport>> {
    report_held_window_in(&runtime_directory()?, slot, held)
}

#[cfg(feature = "ui")]
fn report_held_window_in(
    runtime: &Path,
    slot: &str,
    held: &HeldWindow,
) -> io::Result<Option<HeldWindowReport>> {
    validate_window_slot(slot)?;
    let request = format!("held {}", serde_json::to_string(held)?);
    open_activation(runtime, slot_socket_name(slot), &request, None)
        .map(|connection| connection.map(HeldWindowReport::new))
}

#[cfg(feature = "ui")]
#[derive(Debug, Clone)]
pub struct UiUpdateRequest {
    pub action: UiUpdateAction,
    pub response: std::sync::mpsc::SyncSender<String>,
}

#[cfg(all(feature = "ui", target_os = "linux"))]
impl UiUpdateRequest {
    pub fn answer_recheck(self, result: Result<Option<&str>, &str>) {
        let _ = self.response.try_send(ui_startup_message(result, true));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiUpdateAction {
    #[cfg(target_os = "linux")]
    Recheck(uuid::Uuid),
    Prepare,
    Cancel,
    Commit,
}

/// Owns the per-instance activation socket used by `cagents ui` to focus an
/// already-running window instead of failing the exclusive session lease.
#[cfg(feature = "ui")]
pub struct UiActivationListener {
    socket_path: PathBuf,
    thread: Option<JoinHandle<()>>,
}

#[cfg(feature = "ui")]
impl UiActivationListener {
    pub fn bind(events: async_channel::Sender<UiActivation>) -> io::Result<Self> {
        let runtime_directory = runtime_base()?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "XDG_RUNTIME_DIR is not set to an absolute path",
            )
        })?;
        Self::bind_in(&runtime_directory, events)
    }

    pub fn bind_destination(
        destination: &crate::notifications::Destination,
        events: async_channel::Sender<UiActivation>,
    ) -> io::Result<Self> {
        destination.validate().map_err(io::Error::other)?;
        Self::bind_named(
            &runtime_directory()?,
            destination_socket_name(destination),
            events,
        )
    }

    /// Listens for [`activate_device_reconnect`], for the screen that holds
    /// [`hold_device_reconnect`].
    pub fn bind_device_reconnect(
        slot: &str,
        events: async_channel::Sender<UiActivation>,
    ) -> io::Result<Self> {
        validate_window_slot(slot)?;
        Self::bind_named(
            &runtime_directory()?,
            device_reconnect_socket_name(slot),
            events,
        )
    }

    fn bind_in(
        runtime_directory: &Path,
        events: async_channel::Sender<UiActivation>,
    ) -> io::Result<Self> {
        Self::bind_named(runtime_directory, slot_socket_name(window_slot()), events)
    }

    fn bind_named(
        runtime_directory: &Path,
        socket: String,
        events: async_channel::Sender<UiActivation>,
    ) -> io::Result<Self> {
        require_owned_runtime_directory(runtime_directory)?;
        let socket_path = runtime_directory.join(socket);
        prepare_activation_socket_path(&socket_path)?;
        let listener = bind_activation_socket(&socket_path)?;
        let thread = match thread::Builder::new()
            .name("cagents-ui-activate".into())
            .spawn(move || serve_activation_socket(listener, events))
        {
            Ok(thread) => thread,
            Err(error) => {
                let _ = fs::remove_file(&socket_path);
                return Err(error);
            }
        };
        Ok(Self {
            socket_path,
            thread: Some(thread),
        })
    }
}

#[cfg(feature = "ui")]
impl Drop for UiActivationListener {
    fn drop(&mut self) {
        // One attempt, as for any socket: the serve loop may already be gone.
        let woke = crate::descriptor::with_socket_address(&self.socket_path, |address| {
            crate::descriptor::connect(address)
        })
        .and_then(|mut stream| {
            stream.set_write_timeout(Some(ACTIVATION_IO_TIMEOUT))?;
            writeln!(stream, "shutdown")
        })
        .is_ok();
        if let Some(thread) = self.thread.take()
            && woke
        {
            let _ = thread.join();
        }
        let _ = fs::remove_file(&self.socket_path);
    }
}

/// Asks a running UI to focus its window. Returns `true` when that instance
/// acknowledged the request.
pub fn activate_running_ui() -> io::Result<bool> {
    let Some(runtime_directory) = runtime_base()? else {
        return Ok(false);
    };
    if activate_running_ui_in(&runtime_directory)? {
        return Ok(true);
    }
    for slot in running_window_slots(&runtime_directory)? {
        if activate_window_in(&runtime_directory, &slot)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn activate_running_ui_in(runtime_directory: &Path) -> io::Result<bool> {
    activate_window_in(runtime_directory, PRIMARY_WINDOW)
}

pub fn activate_window(slot: &str) -> io::Result<bool> {
    validate_window_slot(slot)?;
    activate_window_in(&runtime_directory()?, slot)
}

/// Use a desktop portal's activation token without mutating process-wide env.
pub fn activate_window_with_token(slot: &str, token: Option<&str>) -> io::Result<bool> {
    validate_window_slot(slot)?;
    activate_window_at_with_token(&runtime_directory()?, slot, token)
}

/// Ask the owning window to navigate to this exact session. A missing window
/// is reported to the caller, which may reopen its saved slot before retrying.
pub fn activate_window_session(
    slot: &str,
    session: crate::model::TerminalId,
    token: Option<&str>,
) -> io::Result<bool> {
    activate_window_session_in(&runtime_directory()?, slot, session, token)
}

fn activate_window_session_in(
    runtime: &Path,
    slot: &str,
    session: crate::model::TerminalId,
    token: Option<&str>,
) -> io::Result<bool> {
    validate_window_slot(slot)?;
    request_activation(
        runtime,
        slot_socket_name(slot),
        &format!("session {session}"),
        token,
    )
}

/// Asks a device's window to open what one of the device's notices is about.
/// Only that window can: the notice names nothing on this computer. `false`
/// when it has closed.
pub fn activate_window_notice(
    slot: &str,
    notice: uuid::Uuid,
    token: Option<&str>,
) -> io::Result<bool> {
    activate_window_notice_in(&runtime_directory()?, slot, notice, token)
}

fn activate_window_notice_in(
    runtime: &Path,
    slot: &str,
    notice: uuid::Uuid,
    token: Option<&str>,
) -> io::Result<bool> {
    validate_window_slot(slot)?;
    request_activation(
        runtime,
        slot_socket_name(slot),
        &format!("notice {notice}"),
        token,
    )
}

pub fn activate_destination(
    destination: &crate::notifications::Destination,
    token: Option<&str>,
) -> io::Result<bool> {
    destination.validate().map_err(io::Error::other)?;
    let runtime = runtime_directory()?;
    activate_socket_with_token(&runtime, destination_socket_name(destination), token)
}

pub const CEDITOR_NOTIFICATION_ARGUMENT: &str = "--ceditor-notifications";
const CEDITOR_COMPANIONS_MARKER: &str = ".ceditor-companions";
const CEDITOR_COMPANIONS_CONTENT: &[u8] = b"ceditor companions v1\n";

/// An open editor can finish its work after `current` changes. If its alerts
/// need to start a daemon, only an editor from the selected version may do so.
#[doc(hidden)]
pub fn validate_editor_daemon_version(executable: &Path) -> io::Result<()> {
    if let Ok(layout) = crate::update::locate(executable)
        && layout.prefix.join("current").canonicalize()? != layout.version_root
    {
        return Err(io::Error::other(
            "Ceditor has been updated. Reopen Ceditor to reconnect review alerts.",
        ));
    }
    Ok(())
}

/// A fixed local install marker preserves desktop identity when the private
/// CLI restarts its daemon. The editor development runner registers its own
/// desktop entry. A shared release uses the Cagents desktop ID from either
/// launcher.
pub fn notification_daemon_application(
    executable: &Path,
    editor_requested: bool,
) -> io::Result<crate::notifications::Application> {
    let marker = executable.with_file_name(CEDITOR_COMPANIONS_MARKER);
    let installed = match fs::symlink_metadata(&marker) {
        Ok(metadata) => {
            if !metadata.is_file()
                || metadata.mode() & 0o022 != 0
                || !(metadata.uid() == 0 || metadata.uid() == current_uid())
                || metadata.len() != CEDITOR_COMPANIONS_CONTENT.len() as u64
                || fs::read(&marker)? != CEDITOR_COMPANIONS_CONTENT
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "invalid private Ceditor companion marker",
                ));
            }
            true
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => return Err(error),
    };
    if installed || editor_requested {
        // A flag is accepted only with an owned co-installed editor, never a
        // PATH lookup which could silently select another installation.
        resolve_notification_executable(Product::Editor, [Product::Editor.beside(executable)?])?;
        if installed
            || cfg!(feature = "development")
            || resolve_notification_executable(Product::Ui, [Product::Ui.beside(executable)?])
                .is_err()
        {
            return Ok(crate::notifications::Application::Ceditor);
        }
    }
    Ok(crate::notifications::Application::Cagents)
}

pub fn notification_desktop_id(application: crate::notifications::Application) -> &'static str {
    match application {
        crate::notifications::Application::Cagents => APPLICATION_ID,
        crate::notifications::Application::Ceditor if IS_DEVELOPMENT => {
            "io.github.cagents.ceditor.Development"
        }
        crate::notifications::Application::Ceditor => "io.github.cagents.ceditor",
    }
}

fn notification_executable(product: Product) -> io::Result<PathBuf> {
    let daemon = crate::process::current_executable()?;
    let search = env::var_os("PATH").unwrap_or_default();
    resolve_notification_launch(
        product,
        &daemon,
        env::split_paths(&search).map(|p| p.join(product.file_name())),
    )
}

fn resolve_notification_launch(
    product: Product,
    daemon: &Path,
    alternatives: impl IntoIterator<Item = PathBuf>,
) -> io::Result<PathBuf> {
    let primary = if product == Product::Editor
        && let Ok(layout) = crate::update::locate(daemon)
    {
        // The installed launcher follows the selected release and honors a
        // source override even when this daemon still runs from an older tree.
        layout.prefix.join(".ceditor-launcher")
    } else {
        product.beside(daemon)?
    };
    resolve_notification_executable(product, std::iter::once(primary).chain(alternatives))
}

fn resolve_notification_executable(
    product: Product,
    candidates: impl IntoIterator<Item = PathBuf>,
) -> io::Result<PathBuf> {
    for candidate in candidates {
        if !candidate.is_absolute() {
            continue;
        }
        let Ok(path) = candidate.canonicalize() else {
            continue;
        };
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        if meta.is_file()
            && meta.mode() & 0o111 != 0
            && meta.mode() & 0o022 == 0
            && (meta.uid() == 0 || meta.uid() == unsafe { libc::geteuid() })
        {
            return Ok(path);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!(
            "{} is not installed beside the notification service or in an absolute PATH directory; install that application to open this alert",
            product.file_name().to_string_lossy()
        ),
    ))
}

pub fn launch_notification_destination(
    destination: &crate::notifications::Destination,
    token: Option<&str>,
) -> io::Result<()> {
    destination.validate().map_err(io::Error::other)?;
    if destination.application == crate::notifications::Application::Cagents {
        return launch_notification_window(&destination.window, token);
    }
    let mut command = process::Command::new(notification_executable(Product::Editor)?);
    command.args(["--notification-window", &destination.window]);
    command.env_remove("XDG_ACTIVATION_TOKEN");
    if let Some(token) = token.filter(|token| valid_activation_token(token)) {
        command.env("XDG_ACTIVATION_TOKEN", token);
    }
    crate::control::spawn_ui_process(&mut command).map(|_| ())
}

pub fn launch_notification_window(slot: &str, token: Option<&str>) -> io::Result<()> {
    validate_window_slot(slot)?;
    let mut command = process::Command::new(notification_executable(Product::Ui)?);
    command.args(["--window", slot]);
    command.env_remove("XDG_ACTIVATION_TOKEN");
    if let Some(token) = token.filter(|token| valid_activation_token(token)) {
        command.env("XDG_ACTIVATION_TOKEN", token);
    }
    crate::control::spawn_ui_process(&mut command).map(|_| ())
}

fn activate_window_in(runtime_directory: &Path, slot: &str) -> io::Result<bool> {
    let token = env::var("XDG_ACTIVATION_TOKEN").ok();
    activate_window_at_with_token(runtime_directory, slot, token.as_deref())
}

fn valid_activation_token(token: &str) -> bool {
    !token.is_empty()
        && !token.contains('\n')
        && !token.contains('\r')
        && token.len() < MAX_ACTIVATION_LINE_BYTES
}

fn activate_window_at_with_token(
    runtime_directory: &Path,
    slot: &str,
    token: Option<&str>,
) -> io::Result<bool> {
    activate_socket_with_token(runtime_directory, slot_socket_name(slot), token)
}

fn activate_socket_with_token(
    runtime_directory: &Path,
    socket: String,
    token: Option<&str>,
) -> io::Result<bool> {
    request_activation(runtime_directory, socket, "activate", token)
}

/// Sends one activation line and waits for the window to take it. `false`
/// when no window is listening.
fn request_activation(
    runtime_directory: &Path,
    socket: String,
    request: &str,
    token: Option<&str>,
) -> io::Result<bool> {
    open_activation(runtime_directory, socket, request, token)
        .map(|connection| connection.is_some())
}

/// [`request_activation`], keeping the connection on which the window took it.
fn open_activation(
    runtime_directory: &Path,
    socket: String,
    request: &str,
    token: Option<&str>,
) -> io::Result<Option<UnixStream>> {
    require_owned_runtime_directory(runtime_directory)?;
    let socket_path = runtime_directory.join(socket);
    let mut stream = match connect_activation_socket(&socket_path) {
        Ok(stream) => stream,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    stream.set_write_timeout(Some(ACTIVATION_IO_TIMEOUT))?;
    stream.set_read_timeout(Some(ACTIVATION_IO_TIMEOUT))?;
    match token.filter(|token| valid_activation_token(token)) {
        Some(token) => writeln!(stream, "{request} {token}")?,
        None => writeln!(stream, "{request}")?,
    }
    let taken = read_capped_line(&stream)? == "ok";
    Ok(taken.then_some(stream))
}

/// Connects to a window's activation socket. Its full path can exceed a Unix
/// socket address: Darwin's holds 103 bytes, and its runtime directory alone
/// takes about 56 of them, so a window or editor socket named for a UUID
/// would not fit. It is reached as a holder endpoint is, through its directory.
fn connect_activation_socket(path: &Path) -> io::Result<std::os::unix::net::UnixStream> {
    crate::descriptor::with_socket_address(path, |address| {
        crate::descriptor::connect_settled(address)
    })
}

/// Binds a window's activation socket for its owner alone, reaching a path
/// longer than a Unix socket address as [`connect_activation_socket`] does.
#[cfg(feature = "ui")]
fn bind_activation_socket(path: &Path) -> io::Result<UnixListener> {
    crate::descriptor::with_socket_address(path, |address| {
        let listener = crate::descriptor::bind(address)?;
        // On failure drop the listener. A retry may remove a stale socket
        // through prepare_activation_socket_path. Unlinking here could
        // delete a replacement file.
        restrict_activation_socket(address)?;
        Ok(listener)
    })
}

/// Leaves a bound activation socket readable and writable by its owner only.
///
/// `fchmod` on the listener would change only the socket's own inode, not the
/// node bind made, whose mode `connect` checks. So the node is opened by
/// `path` without following a symlink, required to be a socket, and changed
/// through its `/proc/self/fd` link, which needs no glibc support for
/// `AT_SYMLINK_NOFOLLOW`. Binding trusts the runtime directory to protect
/// the name between bind and open, as it does for other runtime entries.
#[cfg(all(feature = "ui", target_os = "linux"))]
fn restrict_activation_socket(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::FileTypeExt;
    let node = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
        .open(path)?;
    if !node.metadata()?.file_type().is_socket() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the activation socket was replaced before it was made private",
        ));
    }
    fs::set_permissions(
        format!("/proc/self/fd/{}", node.as_raw_fd()),
        fs::Permissions::from_mode(PRIVATE_SOCKET_MODE),
    )
}

/// Leaves a bound activation socket readable and writable by its owner only.
///
/// XNU's fchmod refuses a socket with `EINVAL`, so the mode is set through the
/// path just bound, without following a symlink. A process of this user that
/// replaces the socket between bind and chmod could have the mode applied to
/// its replacement instead. No one else can: the runtime directory
/// `runtime_base` creates is verified private, and one named by
/// `XDG_RUNTIME_DIR` is trusted as it is on Linux.
#[cfg(all(feature = "ui", target_os = "macos"))]
fn restrict_activation_socket(path: &Path) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    // SAFETY: the path is a NUL-terminated string that outlives the call.
    let changed = unsafe {
        libc::fchmodat(
            libc::AT_FDCWD,
            path.as_ptr(),
            PRIVATE_SOCKET_MODE,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if changed != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(feature = "ui")]
fn prepare_activation_socket_path(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "activation socket path is a symlink",
                ));
            }
            if metadata.file_type().is_socket() {
                fs::remove_file(path)
            } else {
                Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "activation path exists and is not a socket",
                ))
            }
        }
    }
}

#[cfg(feature = "ui")]
fn serve_activation_socket(listener: UnixListener, events: async_channel::Sender<UiActivation>) {
    loop {
        let Ok((stream, _)) = crate::descriptor::accept(&listener) else {
            break;
        };
        let _ = stream.set_read_timeout(Some(ACTIVATION_IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(ACTIVATION_IO_TIMEOUT));
        match read_activation_request(&stream) {
            Ok(ActivationRequest::Shutdown) => break,
            Ok(ActivationRequest::UpdateReady) => report_cutover_ready(stream),
            #[cfg(target_os = "linux")]
            Ok(ActivationRequest::Update(UiUpdateAction::Recheck(job))) => {
                recheck_cutover_ready(stream, &events, job);
            }
            Ok(ActivationRequest::Activate(token)) => {
                // The acknowledgement is the launcher's proof that a window
                // will be raised: `cagents ui` reports "already running" and
                // spawns nothing once it reads "ok". Hand the event over
                // first, exactly as the update branch below does, so a closed
                // receiver reports a failure instead of a silent no-op.
                if events
                    .send_blocking(UiActivation {
                        token,
                        session: None,
                        notice: None,
                        update: None,
                        held: None,
                    })
                    .is_err()
                {
                    let _ = writeln!(&stream, "error: window is no longer accepting activations");
                    break;
                }
                let _ = writeln!(&stream, "ok");
            }
            Ok(ActivationRequest::Session(session, token)) => {
                if events
                    .send_blocking(UiActivation {
                        token,
                        session: Some(session),
                        notice: None,
                        update: None,
                        held: None,
                    })
                    .is_err()
                {
                    let _ = writeln!(&stream, "error: window is no longer accepting activations");
                    break;
                }
                let _ = writeln!(&stream, "ok");
            }
            Ok(ActivationRequest::Notice(notice, token)) => {
                if events
                    .send_blocking(UiActivation {
                        token,
                        session: None,
                        notice: Some(notice),
                        update: None,
                        held: None,
                    })
                    .is_err()
                {
                    let _ = writeln!(&stream, "error: window is no longer accepting activations");
                    break;
                }
                let _ = writeln!(&stream, "ok");
            }
            Ok(ActivationRequest::Held(window)) => {
                let held = HeldWindowNotice::new(window, stream);
                if events
                    .send_blocking(UiActivation {
                        token: None,
                        session: None,
                        notice: None,
                        update: None,
                        held: Some(held.clone()),
                    })
                    .is_err()
                {
                    let _ = writeln!(
                        &*held.connection,
                        "error: window is no longer accepting activations"
                    );
                    break;
                }
                let _ = writeln!(&*held.connection, "ok");
            }
            Ok(ActivationRequest::Update(action)) => {
                let (response, receiver) = std::sync::mpsc::sync_channel(1);
                if events
                    .send_blocking(UiActivation {
                        token: None,
                        session: None,
                        notice: None,
                        update: Some(UiUpdateRequest { action, response }),
                        held: None,
                    })
                    .is_err()
                {
                    break;
                }
                let response = receiver
                    .recv_timeout(Duration::from_secs(30))
                    .unwrap_or_else(|_| "error: window did not respond".into());
                let _ = writeln!(&stream, "{response}");
            }
            Err(_) => {
                let _ = writeln!(&stream, "error");
            }
        }
    }
}

#[cfg(all(feature = "ui", target_os = "linux"))]
fn recheck_cutover_ready(
    mut stream: UnixStream,
    events: &async_channel::Sender<UiActivation>,
    job: uuid::Uuid,
) {
    static VERIFYING: AtomicBool = AtomicBool::new(false);
    if VERIFYING.swap(true, Ordering::AcqRel) {
        let _ = writeln!(stream, "error: this window is already being verified");
        return;
    }
    let events = events.clone();
    if thread::Builder::new()
        .name("cutover-window-recheck".into())
        .spawn(move || {
            let (response, receiver) = std::sync::mpsc::sync_channel(1);
            if events
                .try_send(UiActivation {
                    token: None,
                    session: None,
                    notice: None,
                    update: Some(UiUpdateRequest {
                        action: UiUpdateAction::Recheck(job),
                        response,
                    }),
                    held: None,
                })
                .is_ok()
            {
                let response = receiver
                    .recv_timeout(CUTOVER_READY_TIMEOUT)
                    .unwrap_or_else(|_| "error: window did not respond".into());
                let _ = writeln!(stream, "{response}");
            }
            VERIFYING.store(false, Ordering::Release);
        })
        .is_err()
    {
        VERIFYING.store(false, Ordering::Release);
    }
}

#[cfg(all(feature = "ui", target_os = "macos"))]
fn report_cutover_ready(mut stream: UnixStream) {
    static WAITING: AtomicBool = AtomicBool::new(false);
    let (ready, changed) = &UI_RESTORATION_READY;
    if *ready
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
    {
        let _ = writeln!(stream, "ready");
        return;
    }
    if WAITING.swap(true, Ordering::AcqRel) {
        let _ = writeln!(stream, "pending");
        return;
    }
    // Leave activation, close, and focus requests responsive during startup.
    if std::thread::Builder::new()
        .name("cutover-window-ready".into())
        .spawn(move || {
            let readiness = ready
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let (readiness, _) = changed
                .wait_timeout_while(readiness, CUTOVER_READY_TIMEOUT, |ready| !*ready)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let response = if *readiness { "ready" } else { "pending" };
            drop(readiness);
            let _ = writeln!(stream, "{response}");
            WAITING.store(false, Ordering::Release);
        })
        .is_err()
    {
        WAITING.store(false, Ordering::Release);
    }
}

#[cfg(all(feature = "ui", target_os = "linux"))]
fn report_cutover_ready(mut stream: UnixStream) {
    static WAITING: AtomicBool = AtomicBool::new(false);
    let (startup, changed) = &WINDOW_STARTUP;
    let state = startup
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(result) = state.result.clone() {
        drop(state);
        let _ = writeln!(stream, "{result}");
        return;
    }
    drop(state);
    if WAITING.swap(true, Ordering::AcqRel) {
        return;
    }
    if std::thread::Builder::new()
        .name("cutover-window-ready".into())
        .spawn(move || {
            if let Ok(timeout) = crate::control::ui_launch_timeout(true) {
                let _ = wait_for_cutover_window(&mut stream, startup, changed, timeout);
            }
            WAITING.store(false, Ordering::Release);
        })
        .is_err()
    {
        WAITING.store(false, Ordering::Release);
    }
}

#[cfg(all(feature = "ui", target_os = "linux"))]
fn wait_for_cutover_window(
    stream: &mut UnixStream,
    startup: &std::sync::Mutex<WindowStartup>,
    changed: &std::sync::Condvar,
    timeout: Duration,
) -> io::Result<()> {
    let started = Instant::now();
    let mut deadline = started + timeout;
    let mut announced = false;
    let mut state = startup
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    loop {
        if let Some(result) = state.result.clone() {
            drop(state);
            return writeln!(stream, "{result}");
        }
        if let Some(items) = state.saved_chats.filter(|_| !announced) {
            announced = true;
            deadline = crate::control::ui_recovery_deadline(started, deadline, items as u64);
            drop(state);
            writeln!(stream, "{UI_LAUNCH_RECOVERY_PROGRESS_PREFIX}{items}")?;
            state = startup
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            continue;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "A saved window is still reopening",
            ));
        }
        (state, _) = changed
            .wait_timeout(state, remaining)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
    }
}

#[cfg(feature = "ui")]
enum ActivationRequest {
    Activate(Option<String>),
    Session(crate::model::TerminalId, Option<String>),
    Notice(uuid::Uuid, Option<String>),
    Held(HeldWindow),
    Shutdown,
    UpdateReady,
    Update(UiUpdateAction),
}

#[cfg(feature = "ui")]
fn read_activation_request(stream: &UnixStream) -> io::Result<ActivationRequest> {
    parse_activation_request(&read_capped_line(stream)?)
}

fn read_capped_line(stream: &UnixStream) -> io::Result<String> {
    let mut line = String::new();
    let read =
        BufReader::new(stream.take(MAX_ACTIVATION_LINE_BYTES as u64 + 1)).read_line(&mut line)?;
    if read == 0 || line.len() > MAX_ACTIVATION_LINE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "activation request was empty or too large",
        ));
    }
    if line.ends_with('\n') {
        line.pop();
        if line.ends_with('\r') {
            line.pop();
        }
    }
    Ok(line)
}

/// What an activation names, and the token that lets its window come forward.
#[cfg(feature = "ui")]
fn activation_identity<T>(identity: &str) -> io::Result<(T, Option<String>)>
where
    T: std::str::FromStr<Err: Into<Box<dyn std::error::Error + Send + Sync>>>,
{
    let (id, token) = identity
        .split_once(' ')
        .map_or((identity, None), |(id, token)| (id, Some(token)));
    if token.is_some_and(|token| !valid_activation_token(token)) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid activation token",
        ));
    }
    id.parse()
        .map(|id| (id, token.map(str::to_owned)))
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

#[cfg(feature = "ui")]
fn parse_activation_request(line: &str) -> io::Result<ActivationRequest> {
    match line.split_once(' ') {
        None if line == "activate" => Ok(ActivationRequest::Activate(None)),
        None if line == "shutdown" => Ok(ActivationRequest::Shutdown),
        None if line == "update-ready" => Ok(ActivationRequest::UpdateReady),
        #[cfg(target_os = "linux")]
        Some(("update-recheck", job)) => uuid::Uuid::parse_str(job)
            .map(|job| ActivationRequest::Update(UiUpdateAction::Recheck(job)))
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error)),
        None if line == "update-prepare" => Ok(ActivationRequest::Update(UiUpdateAction::Prepare)),
        None if line == "update-cancel" => Ok(ActivationRequest::Update(UiUpdateAction::Cancel)),
        None if line == "update-commit" => Ok(ActivationRequest::Update(UiUpdateAction::Commit)),
        Some(("session", identity)) => activation_identity(identity)
            .map(|(session, token)| ActivationRequest::Session(session, token)),
        Some(("notice", identity)) => activation_identity(identity)
            .map(|(notice, token)| ActivationRequest::Notice(notice, token)),
        Some(("held", window)) => {
            let window: HeldWindow = serde_json::from_str(window)?;
            validate_window_slot(&window.slot)?;
            Ok(ActivationRequest::Held(window))
        }
        Some(("activate", token)) if !token.is_empty() => {
            Ok(ActivationRequest::Activate(Some(token.to_owned())))
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "activation request was not recognized",
        )),
    }
}

/// Names this process so a starting window does not mistake it for a UI that
/// predates the session-store lease.
///
/// Every mode of the current UI executable takes it, not only a window that
/// holds the lease: the legacy scan matches any process still named
/// `cagents-ui` that is not running a helper mode.
#[cfg(target_os = "linux")]
pub fn mark_lease_capable_process() -> io::Result<()> {
    fs::write("/proc/self/comm", LEASE_CAPABLE_PROCESS_NAME)
}

/// No macOS release predates the session-store lease, so nothing scans for
/// the name.
#[cfg(target_os = "macos")]
pub fn mark_lease_capable_process() -> io::Result<()> {
    Ok(())
}
fn peer_ui_predates_lease(peer_directory: &Path) -> bool {
    peer_directory.join("cagents-ui").exists() && !peer_directory.join(LEASE_MARKER_FILE).is_file()
}

/// No macOS release predates the session-store lease.
#[cfg(target_os = "macos")]
fn legacy_ui_process_running(_proc_root: &Path, _patience: Duration) -> io::Result<bool> {
    Ok(false)
}

/// Whether a UI that predates the session-store lease runs. A current one also
/// carries the old name until it reaches `main`, so a process with that name
/// is looked at again for `patience` before it counts.
#[cfg(target_os = "linux")]
fn legacy_ui_process_running(proc_root: &Path, patience: Duration) -> io::Result<bool> {
    let mut suspects = Vec::new();
    for entry in fs::read_dir(proc_root)? {
        let Ok(entry) = entry else {
            continue;
        };
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        if pid == process::id() {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if metadata.uid() != current_uid() {
            continue;
        }
        let process = entry.path();
        if looks_like_legacy_ui(&process)? {
            suspects.push(process);
        }
    }
    let started = Instant::now();
    while let Some(process) = suspects.last() {
        if !looks_like_legacy_ui(process)? {
            suspects.pop();
            continue;
        }
        let remaining = patience.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Ok(true);
        }
        std::thread::sleep(PEER_PROBE_POLL.min(remaining));
    }
    Ok(false)
}

/// Whether the process at this `/proc` entry has a legacy UI's name, runs none
/// of the helper modes, and is still alive.
#[cfg(target_os = "linux")]
fn looks_like_legacy_ui(process: &Path) -> io::Result<bool> {
    let Ok(name) = fs::read_to_string(process.join("comm")) else {
        return Ok(false);
    };
    if name.trim_end() != LEGACY_PROCESS_NAME {
        return Ok(false);
    }
    let stat = match fs::read_to_string(process.join("stat")) {
        Ok(stat) => stat,
        Err(error) if process_exited(&error) => return Ok(false),
        Err(error) => return Err(error),
    };
    let fields = stat
        .rsplit_once(')')
        .map(|(_, fields)| fields.split_whitespace().collect::<Vec<_>>())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid legacy UI process state",
            )
        })?;
    let state = fields.first().copied().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "missing legacy UI process state",
        )
    })?;
    // An exited single-thread UI has released its descriptors and
    // cannot write the store, even if its parent never collects it.
    // A zombie leader may still have live worker threads.
    if matches!(state, "Z" | "X") && fields.get(17) == Some(&"1") {
        return Ok(false);
    }
    // Every helper mode postdates the lease, so one still carrying the
    // old name is a lease-aware build's helper. A launcher started
    // before an update can open the progress window from a build that
    // does not rename its helpers; refusing on it would block the
    // update's own windows.
    match runs_helper_mode(process) {
        Ok(true) => Ok(false),
        Err(error) if process_exited(&error) => Ok(false),
        Ok(false) | Err(_) => Ok(true),
    }
}

/// A process that ended after its name was read: opening one of its `/proc`
/// entries then fails with ENOENT, and reading one already open with ESRCH.
#[cfg(target_os = "linux")]
fn process_exited(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound || error.raw_os_error() == Some(libc::ESRCH)
}

/// Unreadable arguments are not evidence of a helper, so they keep the refusal.
#[cfg(target_os = "linux")]
fn runs_helper_mode(process: &Path) -> io::Result<bool> {
    let arguments = fs::read(process.join("cmdline"))?;
    Ok(arguments
        .split(|byte| *byte == 0)
        .nth(1)
        .is_some_and(|mode| HELPER_MODES.iter().any(|helper| helper.as_bytes() == mode)))
}

/// What a graphical login gives its programs, and imports into the systemd
/// user manager, to reach the display, the desktop and the login's agents.
/// Terminals and native agents both receive these, so the two cannot drift.
///
/// `WAYLAND_DISPLAY` without `XDG_SESSION_TYPE=wayland` is not enough:
/// Chromium, for one, then picks X11, whose override-redirect windows reach
/// the compositor through Xwayland without an app ID and open on the person's
/// focused workspace instead of where the compositor's rules would put them.
///
/// The compositors' IPC sockets are included. A program that already holds
/// `WAYLAND_DISPLAY` can drive the desktop through the compositor's virtual
/// input protocols, and the socket sits in the user's own runtime directory,
/// so withholding its name protects nothing; it only breaks the tools that
/// move their windows over IPC rather than guess at a socket.
pub const GRAPHICAL_SESSION_VARIABLES: &[&str] = &[
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "XAUTHORITY",
    "XDG_CURRENT_DESKTOP",
    "XDG_SESSION_DESKTOP",
    "XDG_SESSION_TYPE",
    "DESKTOP_SESSION",
    "SSH_AUTH_SOCK",
    "NIRI_SOCKET",
    "SWAYSOCK",
    "I3SOCK",
    "HYPRLAND_INSTANCE_SIGNATURE",
];

/// Login-scoped runtime session variables that belong to the current desktop or
/// login session rather than a conversation's saved account or configuration.
pub fn is_session_runtime_variable(name: &str) -> bool {
    GRAPHICAL_SESSION_VARIABLES.contains(&name)
        || matches!(name, "DBUS_SESSION_BUS_ADDRESS" | "SSH_AGENT_PID")
}

/// Set by the systemd user unit `cagents daemon boot enable` installs, on the
/// `cagents daemon start` it runs, and passed on to the daemon that starts.
///
/// A daemon started at boot holds the user manager's environment from before
/// any login: no `DISPLAY`, `WAYLAND_DISPLAY` or desktop agent. A graphical
/// login imports those into the user manager later, so such a daemon reads
/// them from there each time it launches a terminal. The daemon consumes the
/// marker at startup so its terminals never inherit it.
pub const DAEMON_AT_BOOT_ENV: &str = "CAGENTS_DAEMON_AT_BOOT";

/// In the instance's runtime directory, beside its socket, the record that
/// the boot unit started a daemon of this instance since the user manager
/// started. An update's replacement daemon is started by the updater, without
/// the marker, and carries on from it. The runtime directory lasts as long as
/// the user manager: until the next boot with lingering, or the last logout
/// without it.
const DAEMON_STARTED_AT_BOOT_FILE: &str = "daemon-started-at-boot";

static DAEMON_AT_BOOT_MARKER: AtomicBool = AtomicBool::new(false);

/// Records and clears [`DAEMON_AT_BOOT_ENV`].
///
/// # Safety
/// Call from the daemon's single-threaded entry point: it changes the
/// process environment.
pub unsafe fn take_daemon_at_boot_marker() {
    if env::var_os(DAEMON_AT_BOOT_ENV).is_some() {
        DAEMON_AT_BOOT_MARKER.store(true, Ordering::Relaxed);
        // SAFETY: the caller guarantees no other thread reads the environment.
        unsafe { env::remove_var(DAEMON_AT_BOOT_ENV) };
    }
}

/// The instance runtime directory the record is in, as the daemon's
/// `RuntimePaths` names it.
pub fn daemon_started_at_boot_directory() -> io::Result<PathBuf> {
    let base = runtime_base()?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "XDG_RUNTIME_DIR is not set to an absolute path",
        )
    })?;
    Ok(base.join(runtime_subdirectory()))
}

/// The record in an instance runtime `directory`.
pub fn daemon_started_at_boot_record(directory: &Path) -> PathBuf {
    directory.join(DAEMON_STARTED_AT_BOOT_FILE)
}

/// Writes the record in `directory` when the boot unit started this daemon.
/// The daemon calls it once it holds its lease and serves, so a start that
/// fails leaves none behind, and `cagents daemon boot disable` removing it
/// later stays removed.
pub fn record_daemon_started_at_boot(directory: &Path) -> io::Result<bool> {
    if !DAEMON_AT_BOOT_MARKER.load(Ordering::Relaxed) {
        return Ok(false);
    }
    write_started_at_boot(&daemon_started_at_boot_record(directory))?;
    Ok(true)
}

fn write_started_at_boot(record: &Path) -> io::Result<()> {
    OpenOptions::new()
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(record)
        .map(drop)
}

/// Whether the boot unit started this daemon, or one it replaced in this
/// boot.
pub fn daemon_started_at_boot() -> bool {
    DAEMON_AT_BOOT_MARKER.load(Ordering::Relaxed)
        || daemon_started_at_boot_directory().is_ok_and(|directory| started_at_boot_in(&directory))
}

/// Whether `directory` holds the record, as a file rather than a link.
fn started_at_boot_in(directory: &Path) -> bool {
    fs::symlink_metadata(daemon_started_at_boot_record(directory))
        .is_ok_and(|metadata| metadata.is_file())
}

#[cfg(test)]
#[test]
fn a_daemon_replacing_one_started_at_boot_carries_on() {
    // Not the real runtime directory: a development daemon there would take
    // the record for its own.
    let runtime = tempfile::tempdir().unwrap();
    let directory = runtime.path();
    assert!(!started_at_boot_in(directory));
    // Without the marker, a daemon records nothing.
    assert!(!record_daemon_started_at_boot(directory).unwrap());
    assert!(!started_at_boot_in(directory));
    // The daemon the unit started records it once it serves...
    DAEMON_AT_BOOT_MARKER.store(true, Ordering::Relaxed);
    let recorded = record_daemon_started_at_boot(directory);
    DAEMON_AT_BOOT_MARKER.store(false, Ordering::Relaxed);
    assert!(recorded.unwrap());
    // ...for its replacement, started by an updater without the marker.
    assert!(started_at_boot_in(directory));
    // `daemon boot disable` removes it, and nothing writes it again.
    let record = daemon_started_at_boot_record(directory);
    fs::remove_file(&record).unwrap();
    assert!(!started_at_boot_in(directory));
    // A link there is not the record, and is not followed.
    let elsewhere = directory.join("elsewhere");
    std::os::unix::fs::symlink(&elsewhere, &record).unwrap();
    assert!(!started_at_boot_in(directory));
    assert!(write_started_at_boot(&record).is_err());
    assert!(!elsewhere.exists());
}

pub const APPLICATION_ID: &str = if IS_DEVELOPMENT {
    "dev.cagents.Cagents.Development"
} else if cfg!(feature = "full") {
    "dev.cagents.Cagents"
} else {
    "dev.cagents.Cagents.Browserless"
};

#[cfg(test)]
pub(crate) mod tests;

#[cfg(all(test, feature = "ui"))]
mod startup_update_tests {
    use super::*;

    /// Only the first window, here or on a device, opens again by itself: a
    /// second one and a device's fresh ones don't.
    #[test]
    fn only_the_primary_window_comes_back_by_itself() {
        let device = Some("build-host");
        let on_device = |slot| crate::device::scoped_window_slot("build-host", slot);
        assert!(slot_comes_back(PRIMARY_WINDOW, None));
        assert!(slot_comes_back(&on_device(PRIMARY_WINDOW), device));
        assert!(!slot_comes_back("window-2", None));
        assert!(!slot_comes_back(&on_device("window-2"), device));
        assert!(!slot_comes_back(
            &crate::device::fresh_window_slot(),
            device
        ));
    }

    #[test]
    fn held_update_fence_is_typed_and_readonly_probe_preserves_original_ownership() {
        let runtime = tempfile::tempdir().unwrap();
        fs::set_permissions(runtime.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let path = runtime
            .path()
            .join(format!("{APPLICATION_LOCK_FILE}.update"));
        let held = owned_lock(&path, libc::LOCK_EX | libc::LOCK_NB).unwrap();
        let original = fs::metadata(&path).unwrap();
        let Err(error) = WindowLease::acquire_in(runtime.path(), false, None) else {
            panic!("original update fence must block startup")
        };
        assert!(is_update_in_progress(&error));
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        assert_eq!(error.to_string(), "an update is in progress");
        assert!(private_lock_is_held(&path).unwrap());
        assert!(owned_lock(&path, libc::LOCK_SH | libc::LOCK_NB).is_err());
        assert_eq!(fs::metadata(&path).unwrap().ino(), original.ino());
        assert_eq!(fs::metadata(&path).unwrap().mode(), original.mode());
        drop(held);
        assert!(!private_lock_is_held(&path).unwrap());
        let missing = runtime.path().join("absent");
        assert!(!private_lock_is_held(&missing).unwrap());
        assert!(!missing.exists());
        assert!(!is_update_in_progress(&io::Error::new(
            io::ErrorKind::PermissionDenied,
            "not an update"
        )));
        assert!(!is_update_in_progress(&io::Error::from_raw_os_error(
            libc::EAGAIN
        )));
    }
    #[test]
    fn a_window_in_another_runtime_directory_cannot_open_the_same_saved_window() {
        let claims = tempfile::tempdir().unwrap();
        let runtimes = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        for runtime in &runtimes {
            fs::set_permissions(runtime.path(), fs::Permissions::from_mode(0o700)).unwrap();
        }
        let open = |runtime: &tempfile::TempDir, new_window| {
            WindowLease::acquire_waiting_in(
                runtime.path(),
                Some(claims.path()),
                false,
                new_window,
                None,
                Duration::ZERO,
                &mut |_| {},
            )
        };
        let (_first, slot) = open(&runtimes[0], false).unwrap();
        assert_eq!(slot, PRIMARY_WINDOW);
        let Err(error) = open(&runtimes[1], false) else {
            panic!("a second session opened the primary window's saved state");
        };
        let refusal = state_claim::state_in_use(&error).expect("a state refusal");
        assert_eq!(refusal.pid(), Some(process::id()));
        // A new window in the other session takes a saved window nobody has
        // open instead.
        let (_second, slot) = open(&runtimes[1], true).unwrap();
        assert_eq!(slot, "window-2");
    }

    #[test]
    fn a_window_does_not_mistake_this_sessions_daemon_for_one_elsewhere() {
        use std::os::unix::fs::DirBuilderExt;

        const DAEMON_RUNTIME: &str = "CAGENTS_TEST_WINDOW_DAEMON_RUNTIME";
        if let Some(daemon_runtime) = env::var_os(DAEMON_RUNTIME).map(PathBuf::from) {
            let lock = daemon_lock_in(&daemon_runtime);
            fs::create_dir_all(lock.parent().unwrap()).unwrap();
            let _held = owned_lock(&lock, libc::LOCK_EX | libc::LOCK_NB).unwrap();
            let _claim = state_claim::claim_daemon_state(&lock, "test-session").unwrap();

            let lease = WindowLease::acquire(false, None);
            if runtime_directory().unwrap().canonicalize().unwrap() == daemon_runtime {
                lease.unwrap_or_else(|error| panic!("window refused its own daemon: {error}"));
            } else {
                let error = lease.err().expect("window accepted a foreign daemon");
                assert_eq!(
                    state_claim::state_in_use(&error).and_then(|refusal| refusal.pid()),
                    Some(process::id()),
                    "{error}"
                );
            }
            return;
        }

        // Each child gets its own environment and window slot.
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let home = root.join("home");
        let daemon_runtime = root.join("daemon");
        let foreign_runtime = root.join("foreign");
        for directory in [&home, &daemon_runtime, &foreign_runtime] {
            fs::DirBuilder::new().mode(0o700).create(directory).unwrap();
        }
        let alias = root.join("alias");
        std::os::unix::fs::symlink(&root, &alias).unwrap();
        for runtime in [alias.join("daemon"), foreign_runtime] {
            let output = process::Command::new(env::current_exe().unwrap())
                .args([
                    "--exact",
                    "instance::startup_update_tests::a_window_does_not_mistake_this_sessions_daemon_for_one_elsewhere",
                ])
                .env(DAEMON_RUNTIME, &daemon_runtime)
                .env("HOME", &home)
                .env("XDG_DATA_HOME", home.join("data"))
                .env("XDG_RUNTIME_DIR", &runtime)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "window launch with runtime {} failed: {}{}",
                runtime.display(),
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
        }
    }

    #[test]
    fn automatic_new_window_skips_an_individually_unreadable_layout_claim() {
        let claims = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        fs::set_permissions(runtime.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let damaged = claims.path().join("window.window-2.lock");
        fs::write(&damaged, b"unrecognized claim").unwrap();
        fs::set_permissions(&damaged, fs::Permissions::from_mode(0o600)).unwrap();
        let open = |requested| {
            WindowLease::acquire_waiting_in(
                runtime.path(),
                Some(claims.path()),
                false,
                true,
                requested,
                Duration::ZERO,
                &mut |_| {},
            )
        };
        let error = open(Some("window-2"))
            .err()
            .expect("exact damaged slot must refuse");
        assert!(state_claim::state_in_use(&error).is_some());
        let (_lease, chosen) = open(None).unwrap();
        assert_eq!(chosen, "window-3");
        assert_eq!(fs::read(&damaged).unwrap(), b"unrecognized claim");
    }

    #[test]
    fn new_window_reports_an_unreadable_claim_directory_before_allocating_a_slot() {
        let root = tempfile::tempdir().unwrap();
        let runtime = root.path().join("runtime");
        fs::create_dir(&runtime).unwrap();
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
        let claims = root.path().join("claims");
        fs::write(&claims, "directory has been replaced by a file").unwrap();
        let error = WindowLease::acquire_waiting_in(
            &runtime,
            Some(&claims),
            false,
            true,
            None,
            Duration::ZERO,
            &mut |_| {},
        )
        .err()
        .expect("a broken claims directory must refuse window startup");
        let reason = state_claim::state_in_use(&error).unwrap();
        assert!(!reason.can_try_another_slot());
        assert!(reason.to_string().contains("unreadable"));
        assert!(!runtime.join(slot_lock_name("window-2")).exists());
    }

    #[test]
    fn a_window_launched_during_daemon_admission_waits_and_then_takes_its_lease() {
        let runtime = tempfile::tempdir().unwrap();
        fs::set_permissions(runtime.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let mut admission =
            Some(daemon_admission::AdmissionFence::acquire_in(runtime.path()).unwrap());
        let mut waited = Vec::new();
        let (lease, slot) = WindowLease::acquire_waiting_in(
            runtime.path(),
            None,
            false,
            false,
            None,
            Duration::from_secs(30),
            &mut |elapsed| {
                waited.push(elapsed);
                if waited.len() == 2 {
                    admission.take();
                }
            },
        )
        .expect("a window opened during daemon startup opens once it is ready");
        assert_eq!(slot, PRIMARY_WINDOW);
        assert_eq!(waited.len(), 2);
        assert!(waited[1] > waited[0], "progress reports the time waited");
        drop(lease);

        // The launch decision distinguishes the outcomes by type, not text.
        let _admission = daemon_admission::AdmissionFence::acquire_in(runtime.path()).unwrap();
        let error = WindowLease::acquire_waiting_in(
            runtime.path(),
            None,
            false,
            false,
            None,
            Duration::from_millis(60),
            &mut |_| {},
        )
        .err()
        .unwrap();
        assert!(!is_update_in_progress(&error));
        assert!(is_daemon_still_starting(&error));
    }

    #[test]
    fn existing_window_activation_still_uses_the_original_private_protocol_during_an_update() {
        let runtime = tempfile::tempdir().unwrap();
        fs::set_permissions(runtime.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let _held = owned_lock(
            &runtime
                .path()
                .join(format!("{APPLICATION_LOCK_FILE}.update")),
            libc::LOCK_EX | libc::LOCK_NB,
        )
        .unwrap();
        let (sender, receiver) = async_channel::unbounded();
        let _listener = UiActivationListener::bind_in(runtime.path(), sender).unwrap();
        assert!(activate_window_at_with_token(runtime.path(), PRIMARY_WINDOW, None).unwrap());
        let activation = receiver.recv_blocking().unwrap();
        assert!(
            activation.update.is_none()
                && activation.session.is_none()
                && activation.token.is_none()
        );
        assert!(
            private_lock_is_held(
                &runtime
                    .path()
                    .join(format!("{APPLICATION_LOCK_FILE}.update"))
            )
            .unwrap()
        );
    }

    /// The window switched to hears which window is still open and why, and
    /// that it no longer is however it goes: the connection ends with it.
    #[test]
    fn a_held_window_is_reported_until_it_lets_go() {
        let runtime = tempfile::tempdir().unwrap();
        fs::set_permissions(runtime.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let held = HeldWindow {
            slot: "primary-other".into(),
            device: Some("dev box".into()),
            reason: "Finish saving.".into(),
        };
        let report =
            |held: &HeldWindow| report_held_window_in(runtime.path(), PRIMARY_WINDOW, held);
        assert!(report(&held).unwrap().is_none(), "no window is open");

        let (sender, receiver) = async_channel::unbounded();
        let _listener = UiActivationListener::bind_in(runtime.path(), sender).unwrap();
        let connection = report(&held).unwrap().expect("the window takes it");
        let notice = receiver.recv_blocking().unwrap().held.unwrap();
        assert_eq!(notice.window, held);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let settles = |within| tokio::time::timeout(within, notice.settled());
                assert!(settles(Duration::from_millis(50)).await.is_err());
                drop(connection);
                assert!(settles(Duration::from_secs(10)).await.is_ok());
            });
    }

    #[test]
    fn relaunch_selected_windows_spawns_saved_slots_concurrently() {
        let runtime = tempfile::tempdir().unwrap();
        fs::set_permissions(runtime.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let barrier = runtime.path().join("arrivals");
        fs::create_dir(&barrier).unwrap();
        let fake_ui = runtime.path().join("fake-ui");
        // Each spawned window creates a marker file and waits until all 3 have
        // started simultaneously before printing `ready\n`. Serial spawning
        // would time out waiting for peers that never start.
        fs::write(
            &fake_ui,
            format!(
                r#"#!/bin/sh
set -eu
slot=unknown
while [ "$#" -gt 0 ]; do
    case "$1" in
        --window) slot=$2; shift 2 ;;
        *) shift ;;
    esac
done
: > "{barrier}/$slot"
deadline=$(( $(date +%s) + 5 ))
while [ "$(ls "{barrier}" | wc -l)" -lt 3 ]; do
    if [ "$(date +%s)" -ge "$deadline" ]; then
        printf 'serial launch deadlock\n' >&2
        exit 1
    fi
    sleep 0.02
done
printf 'ready\n'
"#,
                barrier = barrier.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&fake_ui, fs::Permissions::from_mode(0o700)).unwrap();

        let guard = UiUpdateGuard {
            lock: Some(
                owned_lock(
                    &runtime
                        .path()
                        .join(format!("{APPLICATION_LOCK_FILE}.update")),
                    libc::LOCK_EX | libc::LOCK_NB,
                )
                .unwrap(),
            ),
            runtime: runtime.path().into(),
            _legacy_fence: owned_lock(
                &runtime.path().join(APPLICATION_LOCK_FILE),
                libc::LOCK_SH | libc::LOCK_NB,
            )
            .unwrap(),
            prepared: Vec::new(),
            closed: Vec::new(),
            close: CloseEvidence::default(),
            fallback_executable: Some(runtime.path().join("no-ui-in-tests")),
            restore_policy: WindowRestorePolicy::Ordinary,
        };
        let slots = vec!["primary".into(), "window-2".into(), "window-3".into()];
        let outcomes = guard
            .relaunch_selected_windows(&slots, &fake_ui, |_, _| Ok(true))
            .unwrap();
        for slot in &slots {
            assert!(
                matches!(
                    outcomes.by_slot.get(slot),
                    Some(Ok(RestoredWindow::Ready(None)))
                ),
                "{slot}: {:?}",
                outcomes.by_slot.get(slot)
            );
        }
    }

    #[test]
    fn window_lease_cleans_up_device_files_and_sweeps_dead_entries() {
        let runtime = tempfile::tempdir().unwrap();
        fs::set_permissions(runtime.path(), fs::Permissions::from_mode(0o700)).unwrap();

        // Active device window keeps its .device file during sweep; dead slot
        // .device file is swept once its lock is unheld.
        let (active_lease, active_slot) =
            WindowLease::acquire_in(runtime.path(), false, Some("device-0123456789abcdef"))
                .unwrap();
        let active_device = runtime.path().join(device_identity_file_name(&active_slot));
        fs::write(&active_device, b"build-host").unwrap();

        let dead_slot = "device-fedcba9876543210";
        let dead_device = runtime.path().join(device_identity_file_name(dead_slot));
        fs::write(&dead_device, b"old-host").unwrap();

        assert_eq!(
            sweep_dead_device_files_in(runtime.path(), Duration::ZERO, &[]).unwrap(),
            1
        );
        assert!(!dead_device.exists());
        assert!(active_device.exists());

        // On clean exit (no update fence held), WindowLease::drop removes its .device file.
        drop(active_lease);
        assert!(!active_device.exists());

        // When an update launch fence IS held, device window .device file is preserved for relaunch.
        let (update_lease, update_slot) =
            WindowLease::acquire_in(runtime.path(), false, Some("device-0123456789abcdef"))
                .unwrap();
        let update_device = runtime.path().join(device_identity_file_name(&update_slot));
        fs::write(&update_device, b"build-host").unwrap();
        let _update_fence = owned_lock(
            &daemon_admission::fence_path_in(runtime.path()),
            libc::LOCK_EX | libc::LOCK_NB,
        )
        .unwrap();
        drop(update_lease);
        assert!(update_device.exists());
    }

    /// An update names the device of a window that waits by this file.
    #[test]
    fn a_window_waiting_to_reconnect_keeps_its_device_file() {
        let runtime = tempfile::tempdir().unwrap();
        fs::set_permissions(runtime.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let slot = "device-0123456789abcdef";
        let device = runtime.path().join(device_identity_file_name(slot));
        fs::write(&device, b"build-host").unwrap();
        let screen = owned_lock(
            &runtime.path().join(device_reconnect_lock_name(slot)),
            libc::LOCK_EX | libc::LOCK_NB,
        )
        .unwrap();
        let sweep = || sweep_dead_device_files_in(runtime.path(), Duration::ZERO, &[]).unwrap();
        assert_eq!(sweep(), 0);
        assert!(device.exists());

        drop(screen);
        assert_eq!(sweep(), 1);
        assert!(!device.exists());
    }

    /// `cagents daemon reopen-update-windows` finds their devices by it.
    #[test]
    fn a_window_an_update_may_reopen_keeps_its_device_file() {
        let runtime = tempfile::tempdir().unwrap();
        fs::set_permissions(runtime.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let slot = "device-0123456789abcdef";
        let device = runtime.path().join(device_identity_file_name(slot));
        fs::write(&device, b"build-host").unwrap();
        let sweep = |reopening: &[String]| {
            sweep_dead_device_files_in(runtime.path(), Duration::ZERO, reopening).unwrap()
        };
        assert_eq!(sweep(&[slot.to_owned()]), 0);
        assert!(device.exists());

        assert_eq!(sweep(&[]), 1);
        assert!(!device.exists());
    }

    #[test]
    fn update_guard_maps_would_block_to_clean_busy_message_and_waits() {
        let runtime = tempfile::tempdir().unwrap();
        fs::set_permissions(runtime.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let fence = daemon_admission::fence_path_in(runtime.path());
        let held = owned_lock(&fence, libc::LOCK_EX | libc::LOCK_NB).unwrap();
        let err = owned_lock(&fence, libc::LOCK_EX | libc::LOCK_NB)
            .map_err(|error| {
                if error.kind() == io::ErrorKind::WouldBlock {
                    io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "another update or window launch is in progress; try again in a moment",
                    )
                } else {
                    error
                }
            })
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        assert!(!err.to_string().contains("os error 11"));
        assert!(err.to_string().contains("another update or window launch"));
        drop(held);
    }
}
