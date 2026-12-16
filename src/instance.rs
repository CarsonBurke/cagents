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
    thread::{self, JoinHandle},
};

mod daemon_admission;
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
#[cfg(any(feature = "host", test))]
pub(crate) use daemon_admission::AdmissionFence;
pub use daemon_admission::DAEMON_FENCE_ENV;
#[cfg(feature = "host")]
pub use daemon_admission::DaemonAdmissionGuard;
pub use daemon_admission::DaemonStillStarting;
#[doc(hidden)]
pub use daemon_admission::inherit_daemon_fence;
pub(crate) use daemon_admission::{LaunchFence, daemon_launch_is_updating};

pub use crate::instance_identity::{
    APPLICATION_NAME, DEVELOPMENT_INSTANCE_ENV, IS_DEVELOPMENT, NAME, RUNTIME_SUBDIRECTORY,
    STORAGE_NAME, daemon_lock_in, development_instance, project_dirs, runtime_subdirectory,
    settings_path, storage_name,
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
const ACTIVATION_SOCKET_FILE: &str = if IS_DEVELOPMENT {
    "cagents-development-ui.activate"
} else {
    "cagents-ui.activate"
};
const ACTIVATION_IO_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_ACTIVATION_LINE_BYTES: usize = 4096;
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
pub const RENDER_PAGE_MODE: &str = "--internal-render-page";
/// A device window that could not reopen explains why and tries again.
pub const DEVICE_RECONNECT_MODE: &str = "--device-reconnect";
#[cfg(target_os = "linux")]
const HELPER_MODES: [&str; 6] = [
    CONFIRM_DAEMON_STOP_MODE,
    STARTUP_ERROR_MODE,
    STARTUP_UPDATE_MODE,
    STARTUP_WAIT_MODE,
    RENDER_PAGE_MODE,
    DEVICE_RECONNECT_MODE,
];
const LEASE_MARKER_FILE: &str = ".cagents-ui-lease-v1";
// `full` names the product that ships the embedded browser: it claims that
// package's application id, window class, and peer directory. A UI built with
// `full` but without `integrated-browser` would claim them while running the
// browserless code paths, so refuse the combination instead of shipping an
// identity the binary cannot honour.
//
// macOS ships one product, `full`, whose UI has no integrated browser yet and
// opens saved browser cards in the system browser: there is no browserless
// peer package for it to be confused with.
#[cfg(all(
    target_os = "linux",
    feature = "ui",
    feature = "full",
    not(feature = "integrated-browser")
))]
compile_error!(
    "a `full` UI must select `integrated-browser`; build the browserless UI with \
     --no-default-features --features ui"
);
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

/// Sweep stale `{ACTIVATION_SOCKET_FILE}.{slot}.device` files whose slot lock
/// is unheld and whose modification time is older than `min_age`.
fn sweep_dead_device_files_in(runtime: &Path, min_age: Duration) -> io::Result<usize> {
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
        if validate_window_slot(slot).is_err() {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file() || meta.uid() != uid {
            continue;
        }
        if !min_age.is_zero() {
            let old_enough = meta
                .modified()
                .ok()
                .and_then(|modified| now.duration_since(modified).ok())
                .is_some_and(|age| age >= min_age);
            if !old_enough {
                continue;
            }
        }
        // Only sweep when the window's slot lock is absent or unheld.
        let slot_lock_path = runtime.join(slot_lock_name(slot));
        let _slot_lock = match open_owned_lock_if_exists(&slot_lock_path) {
            Ok(Some(file)) => match owned_file_lock(file, libc::LOCK_EX | libc::LOCK_NB) {
                Ok(lock) => Some(lock),
                Err(_) => continue,
            },
            Ok(None) => None,
            Err(_) => continue,
        };
        // Hold the identity file exclusively before unlinking so concurrent
        // readers cannot observe a half-removed file.
        if let Ok(Some(file)) = open_owned_lock_if_exists(&path)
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
pub(crate) fn private_lock_is_held(path: &Path) -> io::Result<bool> {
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

#[cfg(any(target_os = "linux", feature = "ui"))]
pub(crate) fn update_fence_path() -> io::Result<PathBuf> {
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
}

impl WindowLease {
    /// Take this window's lease, waiting quietly while a starting daemon
    /// holds the launch fence. See [`WindowLease::acquire_waiting`].
    pub fn acquire(new_window: bool, requested: Option<&str>) -> io::Result<Self> {
        Self::acquire_waiting(new_window, requested, &mut |_| {})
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
        #[cfg(target_os = "macos")]
        let publication = crate::install_guard::admit_darwin_state_access()?;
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
        let (lease, slot) = Self::acquire_waiting_in(
            &runtime,
            claims.as_deref(),
            require_state,
            new_window,
            requested,
            daemon_admission::admission_wait_timeout(),
            waiting,
        )?;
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
            if let Err(error) = sweep_dead_device_files_in(&runtime, DEAD_DEVICE_FILE_GRACE) {
                tracing::debug!(%error, "could not sweep stale device runtime files");
            }
            if let Some(dirs) = project_dirs()
                && let Err(error) = crate::device::window_retirement::reap_stale_device_windows(
                    dirs.data_dir(),
                    &runtime,
                    DEAD_DEVICE_FILE_GRACE,
                    Duration::from_secs(3600),
                )
            {
                tracing::debug!(%error, "could not reap stale device window directories");
            }
        }
        crate::worktree_cleanup::register_display_protection();
        WINDOW_SLOT
            .set(slot)
            .map_err(|_| io::Error::other("window slot already initialized"))?;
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
        if !IS_DEVELOPMENT && legacy_ui_process_running(Path::new("/proc"))? {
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
#[cfg(feature = "ui")]
static STARTUP_WAIT_NOTICE: std::sync::Mutex<Option<(process::Child, OwnedLock)>> =
    std::sync::Mutex::new(None);

/// Show a starting window's wait notice until [`dismiss_startup_wait_notice`].
///
/// Launches that wait together wait for the same daemon, so one notice speaks
/// for all of them: while another starting window shows one, this does
/// nothing. The lock outside the window slot namespace ends with its holder.
#[cfg(feature = "ui")]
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

/// Close the wait notice, if one is showing: the window it stood in for has
/// opened, or startup has ended in another way that explains itself.
#[cfg(feature = "ui")]
pub fn dismiss_startup_wait_notice() {
    if let Some((notice, _lock)) = take_startup_wait_notice() {
        close_startup_wait_notice(notice);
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

#[cfg(feature = "ui")]
fn take_startup_wait_notice() -> Option<(process::Child, OwnedLock)> {
    STARTUP_WAIT_NOTICE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
}

#[cfg(feature = "ui")]
fn close_startup_wait_notice(mut notice: process::Child) {
    // The notice holds no state. Signal it here and reap it elsewhere, so
    // neither the UI thread nor an exiting launch waits for its teardown.
    let _ = notice.kill();
    let _ = thread::Builder::new()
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
    let _ = tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default_filter)),
        )
        .with(tracing_subscriber::filter::filter_fn(move |metadata| {
            enabled
                && (!cfg!(feature = "integrated-browser")
                    || !sensitive_browser_diagnostic(metadata.target(), metadata.level()))
        }))
        .with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(io::stderr),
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

pub fn window_database_paths() -> io::Result<Vec<PathBuf>> {
    window_database_paths_at(window_database_path(PRIMARY_WINDOW)?, true)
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
pub(crate) fn try_shared_launch_fence() -> io::Result<OwnedLock> {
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
            let name = match fs::read_to_string(process.join("comm")) {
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
/// Windows launched meanwhile wait for it rather than report an update.
#[cfg(feature = "host")]
pub(crate) fn worktree_mutation_launch_fence() -> io::Result<AdmissionFence> {
    AdmissionFence::acquire()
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
fn drain_path_in(runtime: &Path) -> PathBuf {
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
/// gone past draining and is saving windows or installing.
#[cfg(feature = "host")]
#[doc(hidden)]
pub fn update_fence_held_in(runtime: &Path) -> io::Result<bool> {
    exclusive_lock_is_held(&open_owned_lock(&daemon_admission::fence_path_in(runtime))?)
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
        match Self::observe_at(&daemon_admission::fence_path_in(runtime))? {
            Some(fence) => Ok(Some(fence)),
            None => Self::observe_at(&drain_path_in(runtime)),
        }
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
        .and_then(|runtime| {
            owned_lock(
                &runtime.join(format!("{APPLICATION_LOCK_FILE}.update")),
                libc::LOCK_SH | libc::LOCK_NB,
            )
        })
        .is_err()
}

fn update_window(runtime: &Path, slot: &str, action: &str, timeout: Duration) -> io::Result<()> {
    let mut stream = connect_activation_socket(&runtime.join(slot_socket_name(slot)))?;
    stream.set_read_timeout(Some(timeout.max(Duration::from_millis(1))))?;
    stream.set_write_timeout(Some(ACTIVATION_IO_TIMEOUT))?;
    writeln!(stream, "{action}")?;
    let response = read_capped_line(&stream)?;
    if response == "ok" {
        Ok(())
    } else {
        Err(io::Error::other(format!("window {slot}: {response}")))
    }
}

/// Holds a launch fence while a detached updater cooperatively drains windows.
/// No signal is sent to UI processes. Preparation is reversible; a dirty editor
/// or failed durable save cancels the entire update before any commit is sent.
pub struct UiUpdateGuard {
    lock: Option<OwnedLock>,
    runtime: PathBuf,
    _legacy_fence: OwnedLock,
    prepared: Vec<String>,
    closed: Vec<String>,
    close: CloseEvidence,
    fallback_executable: Option<PathBuf>,
    restore_policy: WindowRestorePolicy,
}

/// A committed window is already closing. After this long its update stops
/// waiting politely: Drop reopens without it, and recovery ends or signals it.
const COMMITTED_WINDOW_EXIT_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a saved window that ignored its close deadline has after SIGTERM.
const SAVED_WINDOW_TERMINATE_GRACE: Duration = Duration::from_secs(5);
/// SIGKILL cannot be refused; this only bounds the kernel's teardown.
const SAVED_WINDOW_KILL_REAP: Duration = Duration::from_secs(5);
/// How often recovery reports a window it is still waiting for.
const UNPROVEN_WINDOW_PROGRESS: Duration = Duration::from_secs(15);

/// A lingering window that cannot be proven to have saved since closing.
struct Unproven<'a> {
    reason: String,
    /// The pinned process of a window that acknowledged closing and has not
    /// been seen to give up its slot: a daemon cannot start beside it.
    /// None for a window that may be healthy, such as one that never
    /// acknowledged or whose slot another process now holds.
    closing: Option<Closing<'a>>,
}

struct Closing<'a> {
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
struct CloseEvidence {
    /// Window processes pinned when the update prepared them, by slot. A
    /// forced close signals exactly that process, never a reused PID.
    pinned: Vec<(String, VerifiedWindow)>,
    /// Slots whose window acknowledged update-commit, with the wall-clock
    /// millisecond at which the commit was requested. Final-flush evidence
    /// recorded before that instant belongs to an earlier save.
    committed: Vec<(String, u64)>,
    #[cfg(target_os = "linux")]
    displays: Option<WindowDisplays>,
}

fn unix_millis_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

fn close_deadline_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        "windows did not finish saving and closing; update cancelled",
    )
}

/// End windows that saved their workspace and acknowledged closing but are
/// still running: SIGTERM to all, one shared grace period, then SIGKILL to
/// any that remain. Every step is logged to the update job.
fn end_saved_windows(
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
                "Window {slot} (pid {pid}) saved its workspace and acknowledged closing, but is still running after {}s; sent SIGTERM.",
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
enum RestoredWindow {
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
    by_slot: BTreeMap<String, io::Result<RestoredWindow>>,
    failed_lease_check: bool,
}

impl WindowRestoreOutcomes {
    fn notes(self, slots: &[String], verifying: bool) -> io::Result<Option<String>> {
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
    #[cfg(target_os = "macos")]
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
            ));
        }
        for slot in &slots {
            self.prepared.push(slot.clone());
            update_window(
                &self.runtime,
                slot,
                "update-prepare",
                deadline.saturating_duration_since(std::time::Instant::now()),
            )?;
        }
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

    fn close_prepared_windows_with(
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
    fn terminate_saved_windows(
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
    fn saved_window(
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
                "has not reported that its workspace was saved".into(),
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

    fn settle_committed_windows_with(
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
                    "Window {slot} is still open after {}s and {reason}; it keeps running beside the restarted terminal service.",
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
                            "Window {slot} (pid {pid}) is still closing, so the terminal service was not restarted. To continue now, end it: kill {pid}, then run: cagents daemon start"
                        ),
                        None => format!(
                            "Window {slot} is still closing, so the terminal service was not restarted. Once it exits, run: cagents daemon start"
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
                            "Window {slot} (pid {pid}) is still closing; the terminal service restarts as soon as it exits. To continue now, end it: kill {pid}"
                        ),
                        None => eprintln!(
                            "Window {slot} is still closing; the terminal service restarts as soon as it exits."
                        ),
                    }
                }
                next_progress = std::time::Instant::now() + progress;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn wait_for_committed_windows_within(&self, timeout: Duration) -> io::Result<()> {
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

    fn relaunch_selected_windows(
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
            false,
            Some(slot),
            None,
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

fn request_cutover_window(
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
const RECONNECT_COMMAND_LIMIT: u64 = 32 * 1024;

#[cfg(target_os = "linux")]
fn device_reconnect_reason(owner: &VerifiedWindow, slot: &str, device: &str) -> Option<String> {
    let mut arguments = Vec::new();
    File::open(format!("/proc/{}/cmdline", owner.pid))
        .ok()?
        .take(RECONNECT_COMMAND_LIMIT + 1)
        .read_to_end(&mut arguments)
        .ok()?;
    parse_device_reconnect_reason(&arguments, slot, device)
}

#[cfg(target_os = "linux")]
fn parse_device_reconnect_reason(arguments: &[u8], slot: &str, device: &str) -> Option<String> {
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
fn connect_cutover_window(runtime: &Path, slot: &str, deadline: Instant) -> io::Result<UnixStream> {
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
fn device_reconnect_shown(slot: &str) -> bool {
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
fn classify_window_launch_error(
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

fn window_failures(errors: &[(impl AsRef<str>, String)], common_to_all: Option<usize>) -> String {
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
const INSTALL_GUARD_FD: i32 = 197;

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

fn validate_install_fence(require_closed: bool) -> io::Result<()> {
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

impl Drop for UiUpdateGuard {
    fn drop(&mut self) {
        for slot in &self.prepared {
            if update_window(&self.runtime, slot, "update-cancel", Duration::from_secs(2)).is_ok() {
                // A UI that already accepted Commit must refuse cancellation.
                self.closed.retain(|candidate| candidate != slot);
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

/// Starts another independent process using the same installed UI executable.
pub fn launch_window(new_window: bool, slot: Option<&str>, source: Option<&str>) -> io::Result<()> {
    let executable = crate::companion::Product::Ui.beside_current()?;
    launch_window_at(
        &executable,
        new_window,
        slot,
        source,
        WindowRestorePolicy::Ordinary,
        #[cfg(target_os = "linux")]
        None,
    )
    .map(|_| ())
}

fn device_reconnect_lock_path(slot: &str) -> io::Result<PathBuf> {
    validate_window_slot(slot)?;
    Ok(runtime_directory()?.join(format!("{APPLICATION_LOCK_FILE}-reconnect-{slot}")))
}

/// Claims the screen that explains why device window `slot` did not open,
/// or `None` when one already does.
pub fn hold_device_reconnect(slot: &str) -> io::Result<Option<OwnedLock>> {
    let path = device_reconnect_lock_path(slot)?;
    // `device_reconnect_showing` holds the lock for an instant to look; a
    // screen holds it for as long as it shows.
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
    new_window: bool,
    slot: Option<&str>,
    source: Option<&str>,
    restore_policy: WindowRestorePolicy,
    #[cfg(target_os = "linux")] display: Option<&WindowDisplay>,
) -> io::Result<Option<String>> {
    let device_name = match slot {
        Some(slot) => window_device_identity(&runtime_directory()?, slot, &crate::device::list()?)?,
        None => crate::device::selected().map(|device| device.name.clone()),
    };
    launch_window_at_with_device(
        executable,
        new_window,
        slot,
        source,
        restore_policy,
        device_name.as_deref(),
        #[cfg(target_os = "linux")]
        display,
    )
}

fn launch_window_at_with_device(
    executable: &Path,
    new_window: bool,
    slot: Option<&str>,
    source: Option<&str>,
    restore_policy: WindowRestorePolicy,
    device_name: Option<&str>,
    #[cfg(target_os = "linux")] display: Option<&WindowDisplay>,
) -> io::Result<Option<String>> {
    if let Some(slot) = slot {
        validate_window_slot(slot)?;
    }
    if let Some(source) = source {
        validate_window_slot(source)?;
    }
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
    if new_window {
        command.arg("--new-window");
    }
    if let Some(slot) = slot {
        command.args(["--window", slot]);
    }
    if let Some(source) = source {
        command.args(["--from-window", source]);
    }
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
        if !IS_DEVELOPMENT && legacy_ui_process_running(Path::new("/proc"))? {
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
    pub update: Option<UiUpdateRequest>,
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
    require_owned_runtime_directory(runtime)?;
    let mut stream = match connect_activation_socket(&runtime.join(slot_socket_name(slot))) {
        Ok(stream) => stream,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Ok(false);
        }
        Err(error) => return Err(error),
    };
    stream.set_write_timeout(Some(ACTIVATION_IO_TIMEOUT))?;
    stream.set_read_timeout(Some(ACTIVATION_IO_TIMEOUT))?;
    match token.filter(|token| valid_activation_token(token)) {
        Some(token) => writeln!(stream, "session {session} {token}")?,
        None => writeln!(stream, "session {session}")?,
    }
    Ok(read_capped_line(&stream)? == "ok")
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
            return Ok(false);
        }
        Err(error) => return Err(error),
    };
    stream.set_write_timeout(Some(ACTIVATION_IO_TIMEOUT))?;
    stream.set_read_timeout(Some(ACTIVATION_IO_TIMEOUT))?;
    let token = token.filter(|token| valid_activation_token(token));
    writeln!(
        stream,
        "{}",
        match token {
            Some(token) => format!("activate {token}"),
            None => "activate".to_owned(),
        }
    )?;
    Ok(read_capped_line(&stream)? == "ok")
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
                        update: None,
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
                        update: None,
                    })
                    .is_err()
                {
                    let _ = writeln!(&stream, "error: window is no longer accepting activations");
                    break;
                }
                let _ = writeln!(&stream, "ok");
            }
            Ok(ActivationRequest::Update(action)) => {
                let (response, receiver) = std::sync::mpsc::sync_channel(1);
                if events
                    .send_blocking(UiActivation {
                        token: None,
                        session: None,
                        update: Some(UiUpdateRequest { action, response }),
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
                    update: Some(UiUpdateRequest {
                        action: UiUpdateAction::Recheck(job),
                        response,
                    }),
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
        Some(("session", identity)) => {
            let (id, token) = identity
                .split_once(' ')
                .map_or((identity, None), |(id, token)| (id, Some(token)));
            if token.is_some_and(|token| !valid_activation_token(token)) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid activation token",
                ));
            }
            id.parse::<crate::model::TerminalId>()
                .map(|id| ActivationRequest::Session(id, token.map(str::to_owned)))
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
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
fn legacy_ui_process_running(_proc_root: &Path) -> io::Result<bool> {
    Ok(false)
}

#[cfg(target_os = "linux")]
fn legacy_ui_process_running(proc_root: &Path) -> io::Result<bool> {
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
        let Ok(name) = fs::read_to_string(entry.path().join("comm")) else {
            continue;
        };
        if name.trim_end() == LEGACY_PROCESS_NAME {
            let stat = match fs::read_to_string(entry.path().join("stat")) {
                Ok(stat) => stat,
                Err(error) if process_exited(&error) => continue,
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
                continue;
            }
            // Every helper mode postdates the lease, so one still carrying the
            // old name is a lease-aware build's helper. A launcher started
            // before an update can open the progress window from a build that
            // does not rename its helpers; refusing on it would block the
            // update's own windows.
            match runs_helper_mode(&entry.path()) {
                Ok(true) => continue,
                Err(error) if process_exited(&error) => continue,
                Ok(false) | Err(_) => return Ok(true),
            }
        }
    }
    Ok(false)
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
mod tests {
    use std::os::unix::fs::symlink;

    use tempfile::tempdir;

    /// A process that holds a lease file's lock owns it; once it lets go of
    /// the lock it does not, though it keeps the file open, and a process
    /// that never opened the file never does. The processes are this test
    /// binary, re-executed.
    #[test]
    fn only_the_process_holding_a_lease_lock_owns_the_lease() {
        use std::io::{BufRead, BufReader, Write};
        const ROLE: &str = "CAGENTS_TEST_LEASE_ROLE";
        const LEASE: &str = "CAGENTS_TEST_LEASE_PATH";
        if let Some(role) = env::var_os(ROLE) {
            let lease = File::open(env::var_os(LEASE).unwrap()).unwrap();
            let flock = |operation| {
                // SAFETY: flock takes no pointer, on a descriptor this owns.
                assert_eq!(unsafe { libc::flock(lease.as_raw_fd(), operation) }, 0);
            };
            let mut line = String::new();
            if role == "holder" {
                flock(libc::LOCK_EX);
                println!("locked");
                std::io::stdin().read_line(&mut line).unwrap();
                flock(libc::LOCK_UN);
                println!("unlocked");
            } else {
                println!("open");
            }
            std::io::stdin().read_line(&mut line).unwrap();
            return;
        }
        let directory = tempdir().unwrap();
        let path = directory.path().join("lease");
        fs::write(&path, "").unwrap();
        let spawn = |role: &str| {
            let mut child = process::Command::new(env::current_exe().unwrap())
                .args([
                    "--exact",
                    "instance::tests::only_the_process_holding_a_lease_lock_owns_the_lease",
                    "--nocapture",
                ])
                .env(ROLE, role)
                .env(LEASE, &path)
                .stdin(process::Stdio::piped())
                .stdout(process::Stdio::piped())
                .spawn()
                .unwrap();
            let lines = BufReader::new(child.stdout.take().unwrap()).lines();
            (child, lines)
        };
        // The harness prints its own lines around the role's.
        let expect = |lines: &mut std::io::Lines<BufReader<process::ChildStdout>>, said: &str| {
            assert!(
                lines.any(|line| line.unwrap() == said),
                "the fixture never said {said}"
            );
        };
        let (mut holder, mut holder_said) = spawn("holder");
        expect(&mut holder_said, "locked");
        let (bystander, mut bystander_said) = spawn("bystander");
        expect(&mut bystander_said, "open");
        let lease = File::open(&path).unwrap();
        let expected = lease.metadata().unwrap();
        let owns = |child: &process::Child| {
            let process = PinnedProcess::open(child.id()).unwrap();
            owns_lease(Path::new("/proc"), &process, &lease, &expected).unwrap()
        };
        let stranger = process::Command::new("sleep")
            .arg("30")
            .stdin(process::Stdio::null())
            .spawn()
            .unwrap();

        assert!(owns(&holder));
        assert!(!owns(&stranger));
        // Linux reads which descriptor holds the lock. Darwin can only see
        // that the file is open while some process holds its lock, so a
        // process holding it open beside the owner passes there too.
        assert_eq!(owns(&bystander), cfg!(target_os = "macos"));

        writeln!(holder.stdin.as_mut().unwrap()).unwrap();
        expect(&mut holder_said, "unlocked");
        assert!(!owns(&holder));
        assert!(!owns(&bystander));

        for mut child in [holder, bystander, stranger] {
            let _ = child.kill();
            child.wait().unwrap();
        }
    }

    use super::*;

    // Isolate the main thread name from parallel lease/peer tests.
    #[cfg(all(feature = "ui", target_os = "linux"))]
    #[test]
    fn lease_capable_process_name_has_only_the_kernel_newline() {
        const CHILD: &str = "CAGENTS_TEST_PROCESS_COMM";
        if env::var_os(CHILD).is_some() {
            mark_lease_capable_process().unwrap();
            assert_eq!(
                fs::read_to_string("/proc/self/comm").unwrap(),
                format!("{LEASE_CAPABLE_PROCESS_NAME}\n")
            );
            let stat = fs::read_to_string("/proc/self/stat").unwrap();
            assert_eq!(stat.lines().count(), 1);
            assert_eq!(
                stat.split_once('(').unwrap().1.split_once(')').unwrap().0,
                LEASE_CAPABLE_PROCESS_NAME
            );
            return;
        }
        let status = process::Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "instance::tests::lease_capable_process_name_has_only_the_kernel_newline",
            ])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    fn confined_file_lock_contends_with_path_lock_and_releases_on_drop() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("receipt.lock");
        let initial = owned_lock(&path, libc::LOCK_EX | libc::LOCK_NB).unwrap();
        drop(initial);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
            .open(&path)
            .unwrap();
        let descriptor = file.as_raw_fd();
        assert_ne!(
            unsafe { libc::fcntl(descriptor, libc::F_GETFD) } & libc::FD_CLOEXEC,
            0
        );
        let held = owned_file_lock(file, libc::LOCK_EX | libc::LOCK_NB).unwrap();
        let busy = owned_lock(&path, libc::LOCK_EX | libc::LOCK_NB)
            .err()
            .unwrap();
        assert!(matches!(busy.raw_os_error(), Some(libc::EWOULDBLOCK)));
        drop(held);
        assert!(owned_lock(&path, libc::LOCK_EX | libc::LOCK_NB).is_ok());
    }

    fn copied_description(file: &File) -> File {
        // dup and fork share the same open-file description. Keeping this copy
        // alive models a child paused between fork and its CLOEXEC boundary.
        file.try_clone().unwrap()
    }

    #[test]
    fn close_alone_retains_flock_in_a_copied_description() {
        let path = tempfile::NamedTempFile::new().unwrap();
        let owner = File::open(path.path()).unwrap();
        assert_eq!(unsafe { libc::flock(owner.as_raw_fd(), libc::LOCK_EX) }, 0);
        let copied = copied_description(&owner);
        drop(owner);
        let error = owned_file_lock(
            File::open(path.path()).unwrap(),
            libc::LOCK_EX | libc::LOCK_NB,
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        // Clean up explicitly so unrelated test forks cannot retain this proof.
        assert_eq!(unsafe { libc::flock(copied.as_raw_fd(), libc::LOCK_UN) }, 0);
    }

    #[test]
    fn scope_exit_releases_shared_and_exclusive_locks_despite_copied_descriptions() {
        for operation in [libc::LOCK_SH, libc::LOCK_EX] {
            let path = tempfile::NamedTempFile::new().unwrap();
            let owner = owned_file_lock(File::open(path.path()).unwrap(), operation).unwrap();
            let copied = copied_description(&owner);
            drop(owner);
            let next = owned_file_lock(
                File::open(path.path()).unwrap(),
                libc::LOCK_EX | libc::LOCK_NB,
            )
            .unwrap();
            drop(copied);
            assert_eq!(
                owned_file_lock(
                    File::open(path.path()).unwrap(),
                    libc::LOCK_EX | libc::LOCK_NB
                )
                .unwrap_err()
                .kind(),
                io::ErrorKind::WouldBlock
            );
            drop(next);
        }
    }

    #[test]
    fn explicit_transfer_preserves_recipient_custody_until_its_scope_ends() {
        let path = tempfile::NamedTempFile::new().unwrap();
        let parent = owned_file_lock(File::open(path.path()).unwrap(), libc::LOCK_EX).unwrap();
        let recipient = owned_file_lock(copied_description(&parent), libc::LOCK_EX).unwrap();
        let unrelated = copied_description(&parent);
        drop(parent.into_file());
        assert_eq!(
            owned_file_lock(
                File::open(path.path()).unwrap(),
                libc::LOCK_EX | libc::LOCK_NB
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::WouldBlock
        );
        drop(recipient);
        let next = owned_file_lock(
            File::open(path.path()).unwrap(),
            libc::LOCK_EX | libc::LOCK_NB,
        )
        .unwrap();
        drop(unrelated);
        drop(next);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn verified_window_requires_its_exact_kernel_flock_not_an_open_descriptor() {
        let runtime = tempfile::tempdir().unwrap();
        let path = runtime.path().join(slot_lock_name(PRIMARY_WINDOW));
        let held = owned_lock(&path, libc::LOCK_EX | libc::LOCK_NB).unwrap();
        let merely_open = File::open(&path).unwrap();
        let expected = held.metadata().unwrap();
        let info =
            fs::read_to_string(format!("/proc/self/fdinfo/{}", merely_open.as_raw_fd())).unwrap();
        assert!(!fdinfo_owns_slot(&info, std::process::id(), &expected));
        let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", held.as_raw_fd())).unwrap();
        assert!(
            fdinfo_owns_slot(&info, std::process::id(), &expected),
            "{info:?}, pid={}, dev={}, ino={}",
            std::process::id(),
            expected.dev(),
            expected.ino()
        );
        assert!(!fdinfo_owns_slot(&info, std::process::id() + 1, &expected));
        let owners = verified_windows_in(runtime.path(), Path::new("/proc")).unwrap();
        assert_eq!(owners.len(), 1);
        assert_eq!(owners[0].executable, env::current_exe().unwrap());
        assert!(owners[0].still_owns_lease().unwrap());
        drop(held);
        assert!(!owners[0].still_owns_lease().unwrap());
        assert!(
            verified_windows_in(runtime.path(), Path::new("/proc"))
                .unwrap()
                .is_empty()
        );
        let held = owned_lock(&path, libc::LOCK_EX | libc::LOCK_NB).unwrap();
        let owners = verified_windows_in(runtime.path(), Path::new("/proc")).unwrap();
        fs::rename(&path, runtime.path().join("replaced-lease")).unwrap();
        let replacement = owned_lock(&path, libc::LOCK_EX | libc::LOCK_NB).unwrap();
        assert!(
            !owners[0].still_owns_lease().unwrap(),
            "an old lock cannot authenticate a replacement slot inode"
        );
        drop(replacement);
        drop(held);
    }

    #[test]
    fn a_live_window_missing_from_the_kernel_lock_index_is_found_by_its_recorded_owner() {
        let runtime = tempfile::tempdir().unwrap();
        let mut held = owned_lock(
            &runtime.path().join(slot_lock_name("second")),
            libc::LOCK_EX | libc::LOCK_NB,
        )
        .unwrap();
        daemon_admission::publish_capability(held.file_mut()).unwrap();
        // /proc/locks can skip a held lock when other locks change while it is
        // read; this index never lists it.
        let proc_root = tempfile::tempdir().unwrap();
        fs::write(proc_root.path().join("locks"), "").unwrap();
        let pid = std::process::id();
        symlink(
            Path::new("/proc").join(pid.to_string()),
            proc_root.path().join(pid.to_string()),
        )
        .unwrap();
        let owners = verified_window_lease_owners_in(runtime.path(), proc_root.path()).unwrap();
        assert_eq!(owners.len(), 1);
        assert_eq!(owners[0].pid(), pid);
        // A held lease that no candidate proves is still refused, not taken
        // for a window that closed.
        let unrecorded = owned_lock(
            &runtime.path().join(slot_lock_name("third")),
            libc::LOCK_EX | libc::LOCK_NB,
        )
        .unwrap();
        let Err(refused) = verified_window_lease_owners_in(runtime.path(), proc_root.path()) else {
            panic!("a held lease no candidate proves was accepted");
        };
        assert_eq!(
            refused.to_string(),
            "cannot authenticate live window third: 0 verified lease owners"
        );
        drop(unrecorded);
        drop(held);
        assert!(
            verified_window_lease_owners_in(runtime.path(), proc_root.path())
                .unwrap()
                .is_empty()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn window_ownership_cannot_combine_different_descriptors() {
        let root = tempfile::tempdir().unwrap();
        let held = owned_lock(&root.path().join("lease"), libc::LOCK_EX | libc::LOCK_NB).unwrap();
        let expected = held.metadata().unwrap();
        let locked_info =
            fs::read_to_string(format!("/proc/self/fdinfo/{}", held.as_raw_fd())).unwrap();
        let process = root.path().join("process");
        fs::create_dir_all(process.join("fd")).unwrap();
        fs::create_dir(process.join("fdinfo")).unwrap();
        // One descriptor names the right file but has no flock. Another has
        // the expected lock record but names a different file: combining the
        // two observations would falsely authenticate this process.
        fs::write(root.path().join("other"), "unrelated").unwrap();
        symlink(root.path().join("lease"), process.join("fd/1")).unwrap();
        symlink(root.path().join("other"), process.join("fd/2")).unwrap();
        fs::write(process.join("fdinfo/1"), "pos: 0\n").unwrap();
        fs::write(process.join("fdinfo/2"), &locked_info).unwrap();
        assert!(!process_owns_slot(&process, std::process::id(), &expected).unwrap());
        fs::write(process.join("fdinfo/1"), locked_info).unwrap();
        assert!(process_owns_slot(&process, std::process::id(), &expected).unwrap());
    }

    #[test]
    fn opaque_editor_identity_preserves_editors_without_blocking_unrelated_hardened_processes() {
        let process = tempfile::tempdir().unwrap();
        for (name, editor) in [
            ("unrelated-daemo", false),
            ("ceditor", true),
            ("ceditor-develop", true),
        ] {
            fs::write(process.path().join("comm"), format!("{name}\n")).unwrap();
            let result = editor_executable(
                process.path(),
                Err(io::Error::from(io::ErrorKind::PermissionDenied)),
            );
            assert_eq!(result.is_err(), editor, "{name}");
            if !editor {
                assert!(result.unwrap().is_none());
            }
        }
        fs::remove_file(process.path().join("comm")).unwrap();
        assert!(
            editor_executable(
                process.path(),
                Err(io::Error::from(io::ErrorKind::PermissionDenied))
            )
            .is_err()
        );
        assert!(
            editor_executable(
                process.path(),
                Err(io::Error::from(io::ErrorKind::NotFound))
            )
            .unwrap()
            .is_none()
        );
        for name in [
            "ceditor",
            "ceditor (deleted)",
            "ceditor-development",
            "ceditor-development (deleted)",
        ] {
            assert!(
                editor_executable(process.path(), Ok(PathBuf::from(name)))
                    .unwrap()
                    .is_some(),
                "{name}"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn automatic_cleanup_preserves_older_and_unregistered_independent_editors() {
        use std::os::unix::fs::symlink;
        let runtime = tempfile::tempdir().unwrap();
        let processes = tempfile::tempdir().unwrap();
        let editor = processes.path().join("245");
        fs::create_dir(&editor).unwrap();
        fs::create_dir(editor.join("fdinfo")).unwrap();
        symlink("/fixture/ceditor", editor.join("exe")).unwrap();
        assert!(verified_editors_in(runtime.path(), processes.path()).is_err());
        // A stale named marker is not evidence of a process-owned kernel lock.
        fs::write(editor_ready_path(runtime.path(), 245), "").unwrap();
        assert!(verified_editors_in(runtime.path(), processes.path()).is_err());
        fs::remove_file(editor.join("exe")).unwrap();
        symlink("/fixture/unrelated-editor", editor.join("exe")).unwrap();
        assert!(
            verified_editors_in(runtime.path(), processes.path())
                .unwrap()
                .is_empty()
        );
        fs::remove_file(editor.join("exe")).unwrap();
        symlink("/fixture/ceditor (deleted)", editor.join("exe")).unwrap();
        assert!(verified_editors_in(runtime.path(), processes.path()).is_err());
    }

    fn guard_in(runtime: &Path) -> UiUpdateGuard {
        UiUpdateGuard {
            lock: Some(
                owned_lock(
                    &runtime.join(format!("{APPLICATION_LOCK_FILE}.update")),
                    libc::LOCK_EX | libc::LOCK_NB,
                )
                .unwrap(),
            ),
            runtime: runtime.into(),
            _legacy_fence: owned_lock(
                &runtime.join(APPLICATION_LOCK_FILE),
                libc::LOCK_SH | libc::LOCK_NB,
            )
            .unwrap(),
            prepared: Vec::new(),
            closed: Vec::new(),
            close: CloseEvidence::default(),
            // Drop's reopen of committed slots must never start a real UI.
            fallback_executable: Some(runtime.join("no-ui-in-tests")),
            restore_policy: WindowRestorePolicy::Ordinary,
        }
    }

    /// The exact successor's copy of the guard's launch fence. It releases by
    /// unlocking the shared description, not merely closing this descriptor:
    /// a sibling test that forks meanwhile holds its own copy until exec, and
    /// a bare close would leave the fence locked for that child.
    #[cfg(target_os = "linux")]
    fn successor_copy(guard: &UiUpdateGuard) -> OwnedLock {
        OwnedLock::held(guard.lock.as_ref().unwrap().try_clone().unwrap())
    }

    /// A process that holds a window slot lease the way a closing window
    /// does, optionally ignoring SIGTERM like a window stuck in teardown.
    struct LingeringWindow(process::Child);

    const LINGERING_LEASE: &str = "CAGENTS_TEST_LINGERING_WINDOW_LEASE";
    const LINGERING_IGNORES_TERM: &str = "CAGENTS_TEST_LINGERING_WINDOW_IGNORES_TERM";
    const LINGERING_SOCKET: &str = "CAGENTS_TEST_LINGERING_WINDOW_SOCKET";
    const LINGERING_READY_REPLY: &str = "CAGENTS_TEST_LINGERING_WINDOW_READY_REPLY";

    impl LingeringWindow {
        fn runtime() -> tempfile::TempDir {
            tempfile::Builder::new()
                .permissions(fs::Permissions::from_mode(0o700))
                .tempdir()
                .unwrap()
        }

        fn spawn(runtime: &Path, slot: &str, ignores_term: bool) -> Self {
            Self::spawn_with(runtime, slot, ignores_term, None)
        }

        /// One that also answers update-prepare and update-commit, as a
        /// window does before it stalls in teardown.
        fn spawn_answering(runtime: &Path, slot: &str) -> Self {
            Self::spawn_with(
                runtime,
                slot,
                false,
                Some("error: recovery-incomplete: shared workspace unavailable"),
            )
        }

        fn spawn_with(
            runtime: &Path,
            slot: &str,
            ignores_term: bool,
            ready_reply: Option<&str>,
        ) -> Self {
            Self::spawn_configured(runtime, slot, ignores_term, ready_reply, |_| {})
        }

        fn spawn_configured(
            runtime: &Path,
            slot: &str,
            ignores_term: bool,
            ready_reply: Option<&str>,
            configure: impl FnOnce(&mut process::Command),
        ) -> Self {
            let lease = runtime.join(slot_lock_name(slot));
            let socket = runtime.join(slot_socket_name(slot));
            let mut command = process::Command::new(env::current_exe().unwrap());
            configure(&mut command);
            if let Some(reply) = ready_reply {
                command
                    .env(LINGERING_SOCKET, &socket)
                    .env(LINGERING_READY_REPLY, reply);
            }
            command
                .args([
                    "--exact",
                    "instance::tests::lingering_window_child",
                    "--include-ignored",
                    "--nocapture",
                ])
                .env(LINGERING_LEASE, &lease)
                .stdout(process::Stdio::null());
            if ignores_term {
                command.env(LINGERING_IGNORES_TERM, "1");
            }
            let mut child = Self(command.spawn().unwrap());
            let pid = child.0.id();
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            // A window publishes its owner just after it takes the lease, and
            // Darwin, with no kernel lock index, proves the owner from that.
            let published = || {
                File::open(&lease).is_ok_and(|lease| {
                    daemon_admission::recorded_owner(&lease).map(|owner| owner.pid()) == Some(pid)
                })
            };
            while !private_lock_is_held(&lease).unwrap()
                || !published()
                || (ready_reply.is_some() && !socket.exists())
            {
                if let Some(status) = child.0.try_wait().unwrap() {
                    panic!("fixture window {slot} exited before it was ready: {status}");
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "the window never took its slot"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            child
        }

        fn exit_signal(&mut self) -> Option<i32> {
            use std::os::unix::process::ExitStatusExt;
            self.0
                .try_wait()
                .unwrap()
                .and_then(|status| status.signal())
        }
    }

    impl Drop for LingeringWindow {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    #[ignore = "child process for saved-window termination tests"]
    fn lingering_window_child() {
        let Some(lease) = env::var_os(LINGERING_LEASE) else {
            return;
        };
        if env::var_os(LINGERING_IGNORES_TERM).is_some() {
            // SAFETY: ignoring a signal installs no handler code.
            unsafe { libc::signal(libc::SIGTERM, libc::SIG_IGN) };
        }
        // Record ownership as a window's lease does: Darwin has no kernel
        // lock index, so the recorded owner is its only candidate.
        let mut lease = owned_lock(Path::new(&lease), libc::LOCK_EX).unwrap();
        daemon_admission::publish_capability(lease.file_mut()).unwrap();
        if let Some(socket) = env::var_os(LINGERING_SOCKET) {
            // The path appears at bind, before listen, so a parent that saw
            // it could be refused: bind apart and move it into place.
            let mut binding = socket.clone();
            binding.push(".binding");
            let listener = crate::descriptor::with_socket_address(Path::new(&binding), |address| {
                crate::descriptor::bind(address)
            })
            .unwrap();
            fs::rename(&binding, &socket).unwrap();
            let ready_reply = env::var(LINGERING_READY_REPLY).unwrap();
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let stream = stream.unwrap();
                    let request = read_capped_line(&stream).unwrap();
                    let response = match request.as_str() {
                        "update-ready" => ready_reply.as_str(),
                        request if request.starts_with("update-recheck ") => {
                            "ready-with-pane-notes: One saved pane needs attention"
                        }
                        _ => "ok",
                    };
                    writeln!(&stream, "{response}").unwrap();
                }
            });
        }
        std::thread::sleep(Duration::from_secs(60));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_live_attach_only_window_can_show_the_retained_recovery_notice() {
        let runtime = LingeringWindow::runtime();
        let mut guard = guard_in(runtime.path());
        let mut window = LingeringWindow::spawn_answering(runtime.path(), "second");
        let executable = env::current_exe().unwrap().canonicalize().unwrap();
        let slots = ["second".to_owned()];

        assert!(guard.verify_cutover_windows(&slots, &executable).is_err());
        guard.set_recovery_restore_only();
        let outcomes = guard
            .verify_cutover_window_outcomes(&slots, &executable, None)
            .unwrap();
        let notes = outcomes.notes(&slots, true).unwrap().unwrap();
        assert_eq!(notes, "Shared workspace unavailable");
        assert!(window.0.try_wait().unwrap().is_none());
        assert_eq!(guard.verified_windows().unwrap()[0].pid(), window.0.id());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn verification_retry_asks_the_same_live_window_for_a_current_verdict() {
        let runtime = LingeringWindow::runtime();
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
        let mut window = LingeringWindow::spawn_answering(runtime.path(), "second");
        let executable = env::current_exe().unwrap().canonicalize().unwrap();
        let slots = ["second".to_owned()];

        let first = guard
            .verify_cutover_windows(&slots, &executable)
            .unwrap_err();
        assert!(
            first
                .to_string()
                .starts_with(UI_LAUNCH_RECOVERY_INCOMPLETE_PREFIX)
        );
        let job = uuid::Uuid::new_v4().to_string();
        let recheck = |slots: &[String]| {
            verified_window_restore_notes(
                slots,
                Ok(WindowRestoreOutcomes::default()),
                guard.verify_cutover_window_outcomes(slots, &executable, Some(&job)),
            )
        };
        let notes = recheck(&slots).unwrap();
        assert_eq!(notes.as_deref(), Some("One saved pane needs attention"));
        assert!(window.0.try_wait().unwrap().is_none());
        assert_eq!(guard.verified_windows().unwrap()[0].pid(), window.0.id());

        fs::create_dir(runtime.path().join(slot_lock_name("broken-lease"))).unwrap();
        let slots = ["broken-lease".to_owned(), "second".to_owned()];
        let failure = recheck(&slots).unwrap_err().to_string();
        assert!(failure.contains("broken-lease"), "{failure}");
        assert!(
            failure.contains("second: One saved pane needs attention"),
            "{failure}"
        );
        assert!(window.0.try_wait().unwrap().is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_failed_slot_does_not_mask_an_already_open_windows_pane_notes() {
        let runtime = LingeringWindow::runtime();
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
        fs::create_dir(runtime.path().join(slot_lock_name("broken-lease"))).unwrap();
        let mut window = LingeringWindow::spawn_with(
            runtime.path(),
            "second",
            false,
            Some("ready-with-pane-notes: Its terminal could not reconnect"),
        );
        let mut clean =
            LingeringWindow::spawn_with(runtime.path(), "third", false, Some(UI_LAUNCH_READY));
        let executable = env::current_exe().unwrap().canonicalize().unwrap();
        let slots = ["broken-lease", "second", "third"].map(str::to_owned);
        let job = uuid::Uuid::new_v4().to_string();
        let launched = WindowRestoreOutcomes {
            by_slot: BTreeMap::from([
                (
                    "second".into(),
                    Ok(RestoredWindow::Ready(Some(
                        "Its terminal could not reconnect".into(),
                    ))),
                ),
                (
                    "third".into(),
                    Ok(RestoredWindow::Ready(Some(
                        "An outdated pane warning".into(),
                    ))),
                ),
            ]),
            ..Default::default()
        };
        let verified = guard.verify_cutover_window_outcomes(&slots, &executable, Some(&job));
        let failure = verified_window_restore_notes(&slots, Ok(launched), verified)
            .unwrap_err()
            .to_string();
        assert!(failure.contains("broken-lease"), "{failure}");
        assert!(
            failure.contains("second: Its terminal could not reconnect"),
            "{failure}"
        );
        assert_eq!(
            failure.matches("Its terminal could not reconnect").count(),
            1
        );
        assert!(!failure.contains("An outdated pane warning"), "{failure}");
        assert!(window.0.try_wait().unwrap().is_none());
        assert!(clean.0.try_wait().unwrap().is_none());
    }

    fn pin_committed(guard: &mut UiUpdateGuard, slot: &str) {
        let window = verified_window_lease_owners_in(&guard.runtime, Path::new("/proc"))
            .unwrap()
            .pop()
            .unwrap();
        guard.close.pinned.push((slot.into(), window));
        guard.close.committed.push((slot.into(), 0));
        guard.closed.push(slot.into());
    }

    #[test]
    fn a_window_without_save_evidence_keeps_running_and_cancels_the_update() {
        let runtime = tempdir().unwrap();
        let mut guard = guard_in(runtime.path());
        let mut window = LingeringWindow::spawn(runtime.path(), "second", false);
        pin_committed(&mut guard, "second");
        let error = guard
            .terminate_saved_windows(Duration::from_secs(45), &|_, _| Ok(false), Duration::ZERO)
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert_eq!(
            window.exit_signal(),
            None,
            "an unsaved window is never signalled"
        );
        // Unacknowledged commit is equally no proof, even with a flush.
        guard.close.committed.clear();
        assert!(
            guard
                .terminate_saved_windows(Duration::from_secs(45), &|_, _| Ok(true), Duration::ZERO)
                .is_err()
        );
        assert_eq!(window.exit_signal(), None);
        // Recovery reports a committed window that never exits, bounded.
        let error = guard
            .wait_for_committed_windows_within(Duration::from_millis(100))
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(error.to_string().contains("second"), "{error}");
    }

    #[test]
    fn a_window_that_exits_while_being_verified_counts_as_closed() {
        let runtime = tempdir().unwrap();
        let mut guard = guard_in(runtime.path());
        let mut window = LingeringWindow::spawn(runtime.path(), "second", false);
        pin_committed(&mut guard, "second");
        // It exits after its slot was listed but before it was verified:
        // its procfs entries vanish, which must not read as unverifiable.
        window.0.kill().unwrap();
        window.0.wait().unwrap();
        let unreadable = |_, _| Err(io::Error::other("no save report"));
        assert!(matches!(
            guard.saved_window("second", &unreadable),
            Ok(None)
        ));
        guard.close.committed.clear();
        assert!(
            matches!(guard.saved_window("second", &unreadable), Ok(None)),
            "an exited window needs no commit acknowledgement either"
        );
    }

    #[test]
    fn a_saved_window_that_lingers_is_terminated_and_the_candidate_starts() {
        let runtime = tempdir().unwrap();
        let mut guard = guard_in(runtime.path());
        let mut window = LingeringWindow::spawn(runtime.path(), "second", false);
        pin_committed(&mut guard, "second");
        let checked = std::cell::Cell::new(None);
        guard
            .terminate_saved_windows(
                Duration::from_secs(45),
                &|pid, since| {
                    checked.set(Some((pid, since)));
                    Ok(true)
                },
                Duration::from_secs(5),
            )
            .unwrap();
        assert_eq!(checked.get(), Some((window.0.id(), 0)));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while window.exit_signal().is_none() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(window.exit_signal(), Some(libc::SIGTERM));
        assert!(running_window_slots(runtime.path()).unwrap().is_empty());
        guard
            .wait_for_committed_windows_within(Duration::from_secs(1))
            .unwrap();
    }

    #[test]
    fn a_window_that_saves_after_commit_but_lingers_is_ended_at_the_close_deadline() {
        let runtime = LingeringWindow::runtime();
        let mut guard = guard_in(runtime.path());
        let mut window = LingeringWindow::spawn_answering(runtime.path(), "second");
        let slots = guard.prepare_windows(Duration::from_secs(5)).unwrap();
        assert_eq!(slots, ["second"]);
        assert_eq!(
            guard.close.pinned.len(),
            1,
            "prepare pins the window process"
        );
        let before_commit = unix_millis_now();
        let checked = std::cell::Cell::new(None);
        guard
            .close_prepared_windows_with(
                &slots,
                Duration::from_millis(300),
                |pid, since| {
                    checked.set(Some((pid, since)));
                    // A save recorded before the commit request is no proof;
                    // this one is recorded after it.
                    Ok(since >= before_commit)
                },
                Duration::from_secs(5),
            )
            .unwrap();
        let (pid, since) = checked
            .get()
            .expect("the deadline consults the save report");
        assert_eq!(pid, window.0.id());
        assert!(since >= before_commit && since <= unix_millis_now());
        assert!(guard.prepared.is_empty(), "closing completed");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while window.exit_signal().is_none() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(window.exit_signal(), Some(libc::SIGTERM));
    }

    #[test]
    fn a_window_whose_only_save_predates_the_commit_cancels_the_update() {
        let runtime = LingeringWindow::runtime();
        let mut guard = guard_in(runtime.path());
        let mut window = LingeringWindow::spawn_answering(runtime.path(), "second");
        let slots = guard.prepare_windows(Duration::from_secs(5)).unwrap();
        let before_commit = unix_millis_now();
        let error = guard
            .close_prepared_windows_with(
                &slots,
                Duration::from_millis(300),
                // The only complete flush was recorded before the commit.
                |_, since| Ok(since < before_commit),
                Duration::ZERO,
            )
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert_eq!(window.exit_signal(), None);
        assert!(
            !guard.prepared.is_empty(),
            "the update still owns a prepared window"
        );
        // Drop must not wait out a window this test keeps alive.
        guard.prepared.clear();
        guard.closed.clear();
    }

    #[test]
    fn rollback_ends_a_saved_committed_window_before_the_daemon_restarts() {
        let runtime = tempdir().unwrap();
        let mut guard = guard_in(runtime.path());
        let mut window = LingeringWindow::spawn(runtime.path(), "second", true);
        pin_committed(&mut guard, "second");
        guard
            .settle_committed_windows_with(
                Duration::from_millis(100),
                |_, _| Ok(true),
                Duration::from_millis(200),
                || false,
                UNPROVEN_WINDOW_PROGRESS,
            )
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while window.exit_signal().is_none() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(window.exit_signal(), Some(libc::SIGKILL));
        assert!(running_window_slots(runtime.path()).unwrap().is_empty());
    }

    #[test]
    fn rollback_waits_for_an_unsaved_window_and_never_kills_it() {
        let runtime = tempdir().unwrap();
        let mut guard = guard_in(runtime.path());
        // It ignores SIGTERM, like a window wedged after acknowledging.
        let mut window = LingeringWindow::spawn(runtime.path(), "second", true);
        pin_committed(&mut guard, "second");
        let polls = std::cell::Cell::new(0);
        let error = guard
            .settle_committed_windows_with(
                Duration::from_millis(100),
                |_, _| Ok(false),
                Duration::ZERO,
                || {
                    polls.set(polls.get() + 1);
                    polls.get() > 20
                },
                Duration::from_millis(100),
            )
            .unwrap_err();
        // Only an interrupt ends the wait; no daemon may start beside it.
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        let pid = window.0.id();
        assert_eq!(
            error.to_string(),
            format!(
                "Window second (pid {pid}) is still closing, so the terminal service was not restarted. To continue now, end it: kill {pid}, then run: cagents daemon start"
            )
        );
        assert_eq!(
            window.exit_signal(),
            None,
            "an unsaved window is never killed"
        );
        assert_eq!(running_window_slots(runtime.path()).unwrap(), ["second"]);
    }

    #[test]
    fn rollback_sends_an_unsaved_window_one_sigterm_and_waits_for_it() {
        let runtime = tempdir().unwrap();
        let mut guard = guard_in(runtime.path());
        let mut window = LingeringWindow::spawn(runtime.path(), "second", false);
        pin_committed(&mut guard, "second");
        guard
            .settle_committed_windows_with(
                Duration::from_millis(100),
                |_, _| Ok(false),
                Duration::ZERO,
                || false,
                UNPROVEN_WINDOW_PROGRESS,
            )
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while window.exit_signal().is_none() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(window.exit_signal(), Some(libc::SIGTERM));
    }

    #[test]
    fn rollback_restarts_beside_a_window_that_never_acknowledged_closing() {
        let runtime = tempdir().unwrap();
        let mut guard = guard_in(runtime.path());
        let mut window = LingeringWindow::spawn(runtime.path(), "second", false);
        pin_committed(&mut guard, "second");
        // Its slot was marked closed before update-commit, but the window
        // never acknowledged it: it may be healthy and never exit. Even a
        // save report must not get it signalled or awaited.
        guard.close.committed.clear();
        guard
            .settle_committed_windows_with(
                Duration::from_millis(100),
                |_, _| Ok(true),
                Duration::ZERO,
                || panic!("a healthy window must not be waited for"),
                UNPROVEN_WINDOW_PROGRESS,
            )
            .unwrap();
        assert_eq!(window.exit_signal(), None);
        assert_eq!(running_window_slots(runtime.path()).unwrap(), ["second"]);
        // A window that never received a commit is not awaited at all.
        guard.closed.clear();
        guard
            .settle_committed_windows_with(
                Duration::from_secs(30),
                |_, _| Ok(true),
                Duration::ZERO,
                || panic!("nothing is closing"),
                UNPROVEN_WINDOW_PROGRESS,
            )
            .unwrap();
        assert_eq!(window.exit_signal(), None);
    }

    #[test]
    fn rollback_restarts_beside_a_slot_another_process_now_holds() {
        let runtime = tempdir().unwrap();
        let mut guard = guard_in(runtime.path());
        let mut first = LingeringWindow::spawn(runtime.path(), "second", false);
        pin_committed(&mut guard, "second");
        // The committed window exits and the user reopens that slot.
        first.0.kill().unwrap();
        first.0.wait().unwrap();
        let mut reopened = LingeringWindow::spawn(runtime.path(), "second", false);
        guard
            .settle_committed_windows_with(
                Duration::from_millis(100),
                |_, _| Ok(false),
                Duration::ZERO,
                || panic!("a reopened window must not be waited for"),
                UNPROVEN_WINDOW_PROGRESS,
            )
            .unwrap();
        assert_eq!(reopened.exit_signal(), None);
    }

    #[test]
    fn a_saved_window_that_ignores_sigterm_is_killed_after_its_grace() {
        let runtime = tempdir().unwrap();
        let mut guard = guard_in(runtime.path());
        let mut window = LingeringWindow::spawn(runtime.path(), "second", true);
        pin_committed(&mut guard, "second");
        guard
            .terminate_saved_windows(
                Duration::from_secs(45),
                &|_, _| Ok(true),
                Duration::from_millis(200),
            )
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while window.exit_signal().is_none() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(window.exit_signal(), Some(libc::SIGKILL));
        assert!(running_window_slots(runtime.path()).unwrap().is_empty());
    }

    #[test]
    fn update_guard_sees_no_windows_without_mistaking_its_own_fence_for_a_legacy_ui() {
        let runtime = tempfile::tempdir().unwrap();
        let lock = owned_lock(
            &runtime
                .path()
                .join(format!("{APPLICATION_LOCK_FILE}.update")),
            libc::LOCK_EX | libc::LOCK_NB,
        )
        .unwrap();
        let legacy = owned_lock(
            &runtime.path().join(APPLICATION_LOCK_FILE),
            libc::LOCK_SH | libc::LOCK_NB,
        )
        .unwrap();
        let guard = UiUpdateGuard {
            lock: Some(lock),
            runtime: runtime.path().into(),
            _legacy_fence: legacy,
            prepared: Vec::new(),
            closed: Vec::new(),
            close: CloseEvidence::default(),
            fallback_executable: None,
            restore_policy: WindowRestorePolicy::Ordinary,
        };
        // A daemon-only update has no windows; the generic probe cannot tell
        // the guard's own shared fence from a window that is still opening.
        assert!(
            verified_windows_within(runtime.path(), Path::new("/proc"), Duration::ZERO).is_err()
        );
        assert!(guard.verified_windows().unwrap().is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn desktop_capture_uses_the_two_verified_window_owners() {
        let runtime = LingeringWindow::runtime();
        let mut guard = guard_in(runtime.path());
        let _x11 =
            LingeringWindow::spawn_configured(runtime.path(), "x11", false, None, |command| {
                command.env_clear().env("DISPLAY", ":99");
            });
        let _wayland =
            LingeringWindow::spawn_configured(runtime.path(), "wayland", false, None, |command| {
                command
                    .env_clear()
                    .env("XDG_RUNTIME_DIR", runtime.path())
                    .env("WAYLAND_DISPLAY", "fixture-wayland");
            });
        guard.capture_window_displays().unwrap();
        let captured = &guard.window_displays().unwrap().slots;
        assert_eq!(captured.len(), 2);
        let value = |slot: &str, key: &str| {
            let mut child = process::Command::new("fixture-ui");
            captured[slot].for_relaunch(&mut child);
            child
                .get_envs()
                .find(|(name, _)| *name == key)
                .and_then(|(_, value)| value.map(OsStr::to_owned))
        };
        use std::ffi::OsStr;
        assert_eq!(value("x11", "DISPLAY"), Some(":99".into()));
        assert_eq!(value("x11", "WAYLAND_DISPLAY"), None);
        assert_eq!(value("wayland", "DISPLAY"), None);
        assert_eq!(
            value("wayland", "WAYLAND_DISPLAY"),
            Some(runtime.path().join("fixture-wayland").into_os_string())
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_update_can_leave_the_launch_fence_with_its_exact_successor() {
        let runtime = tempdir().unwrap();
        let path = runtime
            .path()
            .join(format!("{APPLICATION_LOCK_FILE}.update"));
        let mut guard = guard_in(runtime.path());
        let inherited = successor_copy(&guard);
        guard.leave_launch_fence_with_successor();
        drop(guard);
        assert!(owned_lock(&path, libc::LOCK_EX | libc::LOCK_NB).is_err());
        drop(inherited);
        assert!(owned_lock(&path, libc::LOCK_EX | libc::LOCK_NB).is_ok());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_failed_successor_reopen_waits_on_a_fresh_launch_fence() {
        let runtime = tempfile::tempdir_in("/var/tmp").unwrap();
        let path = daemon_admission::fence_path_in(runtime.path());
        let mut guard = guard_in(runtime.path());
        guard.closed.push(PRIMARY_WINDOW.into());
        let inherited = successor_copy(&guard);
        assert!(matches!(
            guard.wait_after_successor(Duration::ZERO),
            Err(error) if error.kind() == io::ErrorKind::TimedOut
        ));
        // Giving up must not unlock the shared inherited description or queue
        // a delayed takeover that can race a user's next launch.
        assert!(private_lock_is_held(&path).unwrap());
        drop(inherited);
        assert!(!private_lock_is_held(&path).unwrap());
        let mut guard = guard_in(runtime.path());
        guard.closed.push(PRIMARY_WINDOW.into());
        let inherited = successor_copy(&guard);
        let (guard, slots) = std::thread::scope(|scope| {
            let (started, waiting) = std::sync::mpsc::sync_channel(0);
            let waiter = scope.spawn(move || {
                started.send(()).unwrap();
                guard.wait_after_successor(Duration::from_secs(2))
            });
            waiting.recv().unwrap();
            std::thread::sleep(Duration::from_millis(50));
            assert!(!waiter.is_finished(), "reopen raced the inherited fence");
            drop(inherited);
            waiter.join().unwrap().unwrap()
        });
        assert_eq!(slots, [PRIMARY_WINDOW]);
        assert!(private_lock_is_held(&path).unwrap());
        drop(guard);
        assert!(!private_lock_is_held(&path).unwrap());
    }

    #[test]
    fn recovery_guard_relaunch_and_drop_keep_attachment_policy_out_of_ordinary_launches() {
        const CHILD: &str = "CAGENTS_TEST_RECOVERY_WINDOW_POLICY";
        if env::var_os(CHILD).is_some() {
            initialize_window_restore_policy(WindowRestorePolicy::ExistingOnly).unwrap();
            let executable = PathBuf::from(env::var_os("CAGENTS_TEST_WINDOW_EXECUTABLE").unwrap());
            let arguments = PathBuf::from(env::var_os("CAGENTS_TEST_WINDOW_ARGUMENTS").unwrap());
            #[cfg(target_os = "linux")]
            {
                let mut guard = UiUpdateGuard::acquire().unwrap();
                guard.set_fallback_executable(executable.clone());
                guard.set_recovery_restore_only();
                guard.closed.push(PRIMARY_WINDOW.into());
                let inherited = successor_copy(&guard);
                let fence = daemon_admission::fence_path_in(&guard.runtime);
                assert!(matches!(
                    guard.wait_after_successor(Duration::ZERO),
                    Err(error) if error.kind() == io::ErrorKind::TimedOut
                ));
                assert!(private_lock_is_held(&fence).unwrap());
                assert!(
                    !arguments.exists(),
                    "a saved window launched while the successor still held the fence"
                );
                drop(inherited);
            }
            let mut guard = UiUpdateGuard::acquire().unwrap();
            guard.set_recovery_restore_only();
            guard.set_fallback_executable(executable.clone());
            guard.closed.push(PRIMARY_WINDOW.into());
            // Model a fallible recovery after a committed window close.
            drop(guard);
            let drop_arguments = fs::read_to_string(&arguments).unwrap();
            assert!(
                drop_arguments
                    .lines()
                    .any(|arg| arg == RESTORE_EXISTING_ONLY_ARGUMENT)
            );

            let mut guard = UiUpdateGuard::acquire().unwrap();
            guard.set_recovery_restore_only();
            let _reopened = owned_lock(
                &guard.runtime.join(slot_lock_name("second")),
                libc::LOCK_EX | libc::LOCK_NB,
            )
            .unwrap();
            guard
                .relaunch_missing_windows(&[PRIMARY_WINDOW.into(), "second".into()], &executable)
                .unwrap();
            let explicit_arguments = fs::read_to_string(&arguments).unwrap();
            assert!(explicit_arguments.contains("--window\nprimary\n"));
            assert!(
                explicit_arguments
                    .lines()
                    .any(|arg| arg == RESTORE_EXISTING_ONLY_ARGUMENT)
            );

            fs::remove_file(&arguments).unwrap();
            let mut guard = UiUpdateGuard::acquire().unwrap();
            guard.set_recovery_restore_only();
            let mut slots = vec!["broken-lease".to_owned()];
            let lease = guard.runtime.join(slot_lock_name(&slots[0]));
            fs::write(&lease, "saved window evidence").unwrap();
            fs::set_permissions(&lease, fs::Permissions::from_mode(0o644)).unwrap();
            let alias = guard.runtime.join("lease-evidence");
            fs::hard_link(&lease, &alias).unwrap();
            #[cfg(target_os = "linux")]
            {
                let slot = crate::device::scoped_window_slot("unavailable", PRIMARY_WINDOW);
                fs::create_dir(device_reconnect_lock_path(&slot).unwrap()).unwrap();
                slots.push(slot);
            }
            slots.push(PRIMARY_WINDOW.into());
            let failure = guard
                .relaunch_missing_windows(&slots, &executable)
                .unwrap_err()
                .to_string();
            for slot in &slots[..slots.len() - 1] {
                assert!(failure.contains(slot));
            }
            let recovery_arguments = fs::read_to_string(&arguments).unwrap();
            assert!(recovery_arguments.contains("--window\nprimary\n"));
            assert!(recovery_arguments.contains(RESTORE_EXISTING_ONLY_ARGUMENT));

            let guard = UiUpdateGuard::acquire_for_cutover().unwrap();
            let error = guard
                .verify_cutover_windows(&slots, &executable)
                .unwrap_err();
            assert_eq!(error.to_string(), "update ownership is unavailable");
            assert_eq!(fs::read_to_string(&alias).unwrap(), "saved window evidence");
            assert_eq!(fs::metadata(&lease).unwrap().mode() & 0o777, 0o644);
            assert_eq!(fs::metadata(&alias).unwrap().mode() & 0o777, 0o644);
            assert_eq!(fs::metadata(&lease).unwrap().nlink(), 2);
            let failure = guard
                .relaunch_missing_windows(&["broken-lease".into(), "second".into()], &executable)
                .unwrap_err()
                .to_string();
            assert!(failure.contains("broken-lease"));

            // A later ordinary launch from this same process has no recovery
            // argv or environment policy to inherit.
            launch_window_at(
                &executable,
                false,
                Some(PRIMARY_WINDOW),
                None,
                WindowRestorePolicy::Ordinary,
                #[cfg(target_os = "linux")]
                None,
            )
            .unwrap();
            let ordinary_arguments = fs::read_to_string(&arguments).unwrap();
            assert!(
                !ordinary_arguments
                    .lines()
                    .any(|arg| arg == RESTORE_EXISTING_ONLY_ARGUMENT)
            );
            assert!(ordinary_arguments.contains("--window\nprimary\n"));
            return;
        }
        let root = tempdir().unwrap();
        for directory in ["home", "runtime", "config", "data", "cache"] {
            fs::create_dir(root.path().join(directory)).unwrap();
        }
        let executable = root.path().join("fake-ui");
        fs::write(&executable, "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$CAGENTS_TEST_WINDOW_ARGUMENTS\"\nprintf 'ready\\n'\n").unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let name = std::thread::current().name().unwrap().to_owned();
        let output = process::Command::new(env::current_exe().unwrap())
            .args(["--exact", &name, "--nocapture"])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", root.path().join("home"))
            .env("XDG_RUNTIME_DIR", root.path().join("runtime"))
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("XDG_DATA_HOME", root.path().join("data"))
            .env("XDG_CACHE_HOME", root.path().join("cache"))
            .env("CAGENTS_TEST_WINDOW_EXECUTABLE", &executable)
            .env(
                "CAGENTS_TEST_WINDOW_ARGUMENTS",
                root.path().join("arguments"),
            )
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn window_slot_observers_only_report_exclusive_leases() {
        let runtime = tempfile::tempdir().unwrap();
        let path = runtime.path().join(slot_lock_name("second"));
        let probe = owned_lock(&path, libc::LOCK_SH | libc::LOCK_NB).unwrap();
        let metadata = probe.metadata().unwrap();
        assert!(running_window_slots(runtime.path()).unwrap().is_empty());
        assert!(lease_released(&probe, &metadata).unwrap());
        let mut probe = Some(probe);
        let lease = acquire_window_slot(&path, |_| drop(probe.take().unwrap())).unwrap();
        assert!(probe.is_none(), "launch waited for the shared observer");
        assert_eq!(running_window_slots(runtime.path()).unwrap(), ["second"]);
        assert!(!lease_released(&lease, &metadata).unwrap());
        assert_eq!(
            acquire_window_slot(&path, |_| panic!("an exclusive lease is occupied"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock,
        );
    }

    #[cfg(all(feature = "ui", target_os = "linux"))]
    #[test]
    fn a_window_replays_its_startup_progress_to_the_successor() {
        let (mut reporting, mut verifying) = UnixStream::pair().unwrap();
        verifying
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let startup = std::sync::Mutex::new(WindowStartup {
            saved_chats: Some(2),
            result: None,
        });
        let changed = std::sync::Condvar::new();
        std::thread::scope(|scope| {
            let reporter = scope.spawn(|| {
                wait_for_cutover_window(&mut reporting, &startup, &changed, Duration::from_secs(2))
            });
            let progress = read_capped_line(&verifying);
            startup.lock().unwrap().result =
                Some(ui_startup_message(Ok(Some("saved panes")), true));
            changed.notify_all();
            assert_eq!(progress.unwrap(), "recovering: 2");
            assert_eq!(
                crate::control::read_ui_launch_handshake(&mut verifying, Duration::from_secs(2))
                    .unwrap()
                    .as_deref(),
                Some("saved panes")
            );
            reporter.join().unwrap().unwrap();
        });
    }

    #[test]
    fn a_check_for_windows_waits_for_a_window_another_launch_is_starting() {
        let runtime = tempfile::tempdir().unwrap();
        let path = runtime.path().to_path_buf();
        // A starting window shares the application lock before it takes its
        // slot, so for a moment it has no lease owner to verify (#2979).
        let (shared, lock_shared) = std::sync::mpsc::channel();
        let starting = std::thread::spawn(move || {
            let (lease, slot) = WindowLease::acquire_in(&path, true, Some("second")).unwrap();
            drop(lease._slot);
            shared.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(200));
            let mut slot_lock =
                acquire_window_slot(&path.join(slot_lock_name(&slot)), std::thread::sleep).unwrap();
            daemon_admission::publish_capability(slot_lock.file_mut()).unwrap();
            (lease._legacy_fence, slot_lock)
        });
        lock_shared.recv().unwrap();
        // The check joins that window once it holds its slot.
        let owners =
            verified_windows_within(runtime.path(), Path::new("/proc"), Duration::from_secs(10))
                .unwrap();
        assert_eq!(owners.len(), 1);
        assert_eq!(owners[0].pid(), std::process::id());
        let (legacy_fence, slot) = starting.join().unwrap();
        drop(owners);
        drop(slot);

        // A holder that lets go without opening a window leaves no owner.
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            drop(legacy_fence);
        });
        assert!(
            verified_windows_within(runtime.path(), Path::new("/proc"), Duration::from_secs(10))
                .unwrap()
                .is_empty()
        );
        release.join().unwrap();
    }

    #[test]
    fn a_starting_window_waits_out_a_peer_probe_for_legacy_owners() {
        let runtime = tempfile::tempdir().unwrap();
        // A peer launcher's probe holds the application lock exclusively for
        // as long as one flock call; a window starting meanwhile still opens.
        let probe = owned_lock(
            &runtime.path().join(APPLICATION_LOCK_FILE),
            libc::LOCK_EX | libc::LOCK_NB,
        )
        .unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            drop(probe);
        });
        share_application_lock_within(runtime.path(), Duration::from_secs(10)).unwrap();
        release.join().unwrap();
        // A legacy UI's exclusive lease outlasts that allowance.
        let legacy = ApplicationLease::acquire_in(runtime.path()).unwrap();
        let Err(refused) = WindowLease::acquire_in(runtime.path(), false, None) else {
            panic!("a window opened beside a legacy UI");
        };
        assert_eq!(refused.kind(), io::ErrorKind::WouldBlock);
        assert_eq!(refused.to_string(), OLDER_WINDOW_RUNNING);
        drop(legacy);
        assert_eq!(
            WindowLease::acquire_in(runtime.path(), false, None)
                .unwrap()
                .1,
            PRIMARY_WINDOW
        );
    }

    #[test]
    fn a_check_for_windows_refuses_a_legacy_ui_once_its_lock_outlasts_a_probe() {
        let runtime = tempfile::tempdir().unwrap();
        let legacy = ApplicationLease::acquire_in(runtime.path()).unwrap();
        let started = std::time::Instant::now();
        let Err(refused) =
            verified_windows_within(runtime.path(), Path::new("/proc"), UNLEASED_OWNER_PATIENCE)
        else {
            panic!("a legacy UI's lease was read as absence");
        };
        let waited = started.elapsed();
        assert_eq!(refused.kind(), io::ErrorKind::WouldBlock);
        assert_eq!(refused.to_string(), OLDER_WINDOW_RUNNING);
        // Refused once the lease outlasts a peer's probe, not after the whole
        // wait for a starting window.
        assert!(
            (PEER_PROBE_ALLOWANCE..UNLEASED_OWNER_PATIENCE).contains(&waited),
            "refused after {waited:?}"
        );
        drop(legacy);
    }

    #[test]
    fn a_check_for_windows_never_reads_peer_probes_as_a_legacy_ui() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let runtime = tempfile::tempdir().unwrap();
        let shared_runtime = runtime.path().to_path_buf();
        let path = runtime.path().join(APPLICATION_LOCK_FILE);
        // A holder with no window lease keeps the lock shared, except for the
        // moments a peer's probe holds it exclusively.
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let peer = std::thread::spawn({
            let stop = stop.clone();
            move || {
                while !stop.load(Ordering::Relaxed) {
                    let probe = owned_lock(&path, libc::LOCK_EX | libc::LOCK_NB);
                    std::thread::sleep(Duration::from_millis(1));
                    drop(probe);
                    // The check's own probe may hold it for a moment too.
                    let shared = share_application_lock(&shared_runtime).unwrap();
                    std::thread::sleep(Duration::from_millis(9));
                    drop(shared);
                }
            }
        });
        let result =
            verified_windows_within(runtime.path(), Path::new("/proc"), Duration::from_secs(1));
        stop.store(true, Ordering::Relaxed);
        peer.join().unwrap();
        // The check may slip between the holds and find no windows, or give
        // up on a window that never opens, but never names an older one.
        match result {
            Ok(windows) => assert!(windows.is_empty()),
            Err(error) => assert_eq!(
                error.to_string(),
                "another cagents window is still opening; try again in a moment"
            ),
        }
    }

    #[test]
    fn recovery_rejects_unknown_legacy_ownership_and_pending_handoff() {
        let runtime = tempfile::tempdir().unwrap();
        let refusal = || {
            let Err(refused) =
                verified_windows_within(runtime.path(), Path::new("/proc"), Duration::ZERO)
            else {
                panic!("unleased application ownership was read as absence");
            };
            assert_eq!(refused.kind(), io::ErrorKind::WouldBlock);
            refused.to_string()
        };
        let legacy = ApplicationLease::acquire_in(runtime.path()).unwrap();
        assert_eq!(
            refusal(),
            "an older cagents window is running; close it and try again"
        );
        drop(legacy);
        let unleased = owned_lock(
            &runtime.path().join(APPLICATION_LOCK_FILE),
            libc::LOCK_SH | libc::LOCK_NB,
        )
        .unwrap();
        assert_eq!(
            refusal(),
            "another cagents window is still opening; try again in a moment"
        );
        drop(unleased);
        let update = runtime
            .path()
            .join(format!("{APPLICATION_LOCK_FILE}.update"));
        let handoff = owned_lock(&update, libc::LOCK_EX | libc::LOCK_NB).unwrap();
        assert!(owned_lock(&update, libc::LOCK_SH | libc::LOCK_NB).is_err());
        drop(handoff);
        assert!(owned_lock(&update, libc::LOCK_SH | libc::LOCK_NB).is_ok());
    }

    #[cfg(any(feature = "host", feature = "ui"))]
    #[test]
    fn browser_credentials_are_excluded_even_with_explicit_trace_targets() {
        use tracing_subscriber::{Layer, layer::SubscriberExt};
        struct Observe(std::sync::Arc<std::sync::atomic::AtomicUsize>);
        impl<S: tracing::Subscriber> Layer<S> for Observe {
            fn on_event(
                &self,
                _: &tracing::Event<'_>,
                _: tracing_subscriber::layer::Context<'_, S>,
            ) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        let seen = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let subscriber = tracing_subscriber::registry()
            .with(tracing_subscriber::EnvFilter::new(
                "trace,net::cookie=trace,net::http_loader=trace",
            ))
            .with(tracing_subscriber::filter::filter_fn(|metadata| {
                !sensitive_browser_diagnostic(metadata.target(), metadata.level())
            }))
            .with(Observe(seen.clone()));
        crate::test_tracing::with_thread_subscriber(subscriber, || {
            tracing::debug!(target: "net::cookie", "fixture bearer cookie must be filtered");
            // Upstream network crates can emit complete Cookie headers at INFO.
            tracing::info!(target: "net::cookie_storage", " === COOKIES SENT: session=fixture-bearer");
            tracing::debug!(target: "net::http_loader", "fixture cookie headers must be filtered");
            tracing::trace!(target: "zbus::message", "fixture secret-store reply must be filtered");
            // Dependencies using `log` have different callsites from native
            // tracing events. Exercise the production bridge too.
            for level in [
                tracing_log::log::Level::Info,
                tracing_log::log::Level::Debug,
            ] {
                tracing_log::format_trace(
                    &tracing_log::log::Record::builder()
                        .target("net::cookie_storage")
                        .level(level)
                        .args(format_args!("session=fixture-bearer"))
                        .build(),
                )
                .unwrap();
            }
            tracing::warn!(target: "net::http_loader", "ordinary connection failure");
            tracing::debug!(target: "cagents::browser", "ordinary app diagnostic");
            for (target, level) in [
                ("net::http_loader", tracing_log::log::Level::Warn),
                ("cagents::browser", tracing_log::log::Level::Info),
            ] {
                tracing_log::format_trace(
                    &tracing_log::log::Record::builder()
                        .target(target)
                        .level(level)
                        .args(format_args!("ordinary diagnostic"))
                        .build(),
                )
                .unwrap();
            }
        });
        assert_eq!(seen.load(Ordering::Relaxed), 4);
    }

    #[test]
    fn scoped_locks_release_inherited_descriptions_on_early_error() {
        let runtime = tempdir().unwrap();
        let path = runtime.path().join("early-error.lock");
        let mut inherited = None;
        let mut acquire_then_fail = || -> io::Result<()> {
            let lock = owned_lock(&path, libc::LOCK_SH | libc::LOCK_NB)?;
            inherited = Some(lock.try_clone()?);
            Err(io::Error::other("a later acquisition failed"))
        };
        assert!(acquire_then_fail().is_err());
        // The duplicated description models a child between fork and exec.
        // It remains open, but must no longer hold the abandoned shared lock.
        assert!(inherited.is_some());
        assert!(owned_lock(&path, libc::LOCK_EX | libc::LOCK_NB).is_ok());
    }

    #[test]
    fn a_device_window_that_cannot_reopen_does_not_take_the_update_back() {
        let device = "build-host";
        let slots =
            ["primary", "second"].map(|slot| crate::device::scoped_window_slot(device, slot));
        let launched = WindowRestoreOutcomes {
            by_slot: BTreeMap::from([
                (
                    slots[0].clone(),
                    classify_window_launch_error(
                        io::Error::other("device runs an older cagents"),
                        Some(device.into()),
                    ),
                ),
                (
                    slots[1].clone(),
                    classify_window_launch_error(
                        io::Error::other("device could not be reached"),
                        Some(device.into()),
                    ),
                ),
            ]),
            ..Default::default()
        };
        let verified = WindowRestoreOutcomes {
            by_slot: slots
                .iter()
                .map(|slot| {
                    (
                        slot.clone(),
                        Ok(RestoredWindow::Reconnecting {
                            device: device.into(),
                            note: None,
                        }),
                    )
                })
                .collect(),
            ..Default::default()
        };
        assert_eq!(
            verified_window_restore_notes(&slots, Ok(launched), Ok(verified)).unwrap(),
            Some(format!(
                "window 1 on {device}: Device runs an older cagents; window 2 on {device}: Device could not be reached"
            ))
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cutover_replays_the_reason_from_an_already_open_device_reconnect_screen() {
        let slot = "device-primary";
        let device = "build-host";
        let command = b"cagents-ui\0--device-reconnect\0{\"device\":\"build-host\",\"slot\":\"device-primary\",\"reason\":\"device refused\\nprotocol 42\"}\0";
        let note = parse_device_reconnect_reason(command, slot, device).unwrap();
        assert!(parse_device_reconnect_reason(command, "other", device).is_none());
        assert!(parse_device_reconnect_reason(command, slot, "other").is_none());
        assert!(
            parse_device_reconnect_reason(&command[..command.len() - 1], slot, device).is_none()
        );

        let slots = ["primary".to_owned(), slot.to_owned()];
        let verified = WindowRestoreOutcomes {
            by_slot: BTreeMap::from([
                ("primary".into(), Ok(RestoredWindow::Ready(None))),
                (
                    slot.into(),
                    Ok(RestoredWindow::Reconnecting {
                        device: device.into(),
                        note: Some(note),
                    }),
                ),
            ]),
            ..WindowRestoreOutcomes::default()
        };
        assert_eq!(
            verified_window_restore_notes(
                &slots,
                Ok(WindowRestoreOutcomes::default()),
                Ok(verified)
            )
            .unwrap()
            .as_deref(),
            Some("the window on build-host: Device refused protocol 42")
        );
    }

    #[test]
    fn cutover_keeps_launch_warnings_when_the_same_windows_fail_verification() {
        let slots = ["primary", "device-primary"].map(str::to_owned);
        let launched = WindowRestoreOutcomes {
            by_slot: BTreeMap::from([
                (
                    slots[0].clone(),
                    Ok(RestoredWindow::Ready(Some(
                        "one pane needs attention".into(),
                    ))),
                ),
                (
                    slots[1].clone(),
                    Ok(RestoredWindow::Reconnecting {
                        device: "build-host".into(),
                        note: Some("device refused startup".into()),
                    }),
                ),
            ]),
            ..Default::default()
        };
        let verified = WindowRestoreOutcomes {
            by_slot: slots
                .iter()
                .map(|slot| {
                    (
                        slot.clone(),
                        Err(io::Error::other("the window lost its lease")),
                    )
                })
                .collect(),
            ..Default::default()
        };
        let error = verified_window_restore_notes(&slots, Ok(launched), Ok(verified))
            .unwrap_err()
            .to_string();
        assert!(error.contains("primary: The window lost its lease"));
        assert!(error.contains("one pane needs attention"));
        assert!(error.contains("device-primary: The window lost its lease"));
        assert!(error.contains("device refused startup"));
    }

    #[test]
    fn cutover_keeps_launch_warnings_when_global_verification_fails() {
        let slots = ["second", "device-primary", "first"].map(str::to_owned);
        let launched = WindowRestoreOutcomes {
            by_slot: BTreeMap::from([
                (
                    "second".into(),
                    Ok(RestoredWindow::Ready(Some(
                        "one pane needs attention".into(),
                    ))),
                ),
                (
                    "device-primary".into(),
                    Ok(RestoredWindow::Reconnecting {
                        device: "build-host".into(),
                        note: Some("device refused startup".into()),
                    }),
                ),
                ("first".into(), Err(io::Error::other("no display"))),
            ]),
            ..WindowRestoreOutcomes::default()
        };
        let error = verified_window_restore_notes(
            &slots,
            Ok(launched),
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "update verification unavailable",
            )),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(
            error.to_string(),
            "update verification unavailable\nfirst: No display\nsecond: One pane needs attention; the window on build-host: Device refused startup"
        );
    }

    #[test]
    fn device_window_relaunch_retains_target_and_missing_identity_fails_closed() {
        let runtime = tempdir().unwrap();
        let device = crate::device::Device {
            name: "build-host".into(),
            host: "build-host".into(),
            executable: "cagents".into(),
        };
        let slot = crate::device::scoped_window_slot("build-host", "primary");
        assert!(
            window_device_identity(runtime.path(), &slot, std::slice::from_ref(&device)).is_err()
        );
        fs::write(
            runtime
                .path()
                .join(format!("{ACTIVATION_SOCKET_FILE}.{slot}.device")),
            "build-host",
        )
        .unwrap();
        assert_eq!(
            window_device_identity(runtime.path(), &slot, std::slice::from_ref(&device)).unwrap(),
            Some("build-host".into())
        );
        assert!(window_device_identity(runtime.path(), &slot, &[]).is_err());
        assert_eq!(
            window_device_identity(runtime.path(), "build-host-primary", &[device]).unwrap(),
            None
        );
    }

    #[test]
    fn saved_window_enumeration_retains_inactive_stores_and_refuses_excess() {
        let root = tempdir().unwrap();
        let primary = root.path().join("sessions.sqlite3");
        let old = root.path().join("windows/september-copy/sessions.sqlite3");
        fs::create_dir_all(old.parent().unwrap()).unwrap();
        fs::write(&old, "original legacy store bytes").unwrap();
        let mut expected = vec![primary.clone(), old.clone()];
        expected.sort();
        assert_eq!(
            window_database_paths_at(primary.clone(), true).unwrap(),
            expected
        );
        assert_eq!(fs::read(&old).unwrap(), b"original legacy store bytes");
        for index in 0..1023 {
            let path = root
                .path()
                .join(format!("windows/old-{index}/sessions.sqlite3"));
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, []).unwrap();
        }
        assert!(
            window_database_paths_at(primary, true)
                .unwrap_err()
                .to_string()
                .contains("bounded store limit")
        );
        assert_eq!(fs::read(&old).unwrap(), b"original legacy store bytes");
    }

    #[test]
    fn window_leases_allow_multiple_slots_and_reuse_only_closed_slots() {
        let runtime = tempdir().unwrap();
        let (primary, name) = WindowLease::acquire_in(runtime.path(), false, None).unwrap();
        assert_eq!(name, PRIMARY_WINDOW);
        let (second, name) = WindowLease::acquire_in(runtime.path(), true, None).unwrap();
        assert_eq!(name, "window-2");
        assert!(WindowLease::acquire_in(runtime.path(), false, Some("window-2")).is_err());
        let (third, name) = WindowLease::acquire_in(runtime.path(), true, None).unwrap();
        assert_eq!(name, "window-3");
        assert!(ApplicationLease::acquire_in(runtime.path()).is_err());
        // Duplicate descriptions model a child between fork and exec.
        let _inherited_slot = second._slot.try_clone().unwrap();
        let _inherited_legacy_fence = second._legacy_fence.try_clone().unwrap();
        drop(second);
        let (reopened, name) = WindowLease::acquire_in(runtime.path(), true, None).unwrap();
        assert_eq!(name, "window-2");
        drop(primary);
        drop(third);
        drop(reopened);
        assert!(ApplicationLease::acquire_in(runtime.path()).is_ok());
    }

    #[test]
    fn update_launch_fence_blocks_new_windows_and_retains_old_version_fence() {
        let runtime = tempdir().unwrap();
        let lock = owned_lock(
            &runtime
                .path()
                .join(format!("{APPLICATION_LOCK_FILE}.update")),
            libc::LOCK_EX | libc::LOCK_NB,
        )
        .unwrap();
        let legacy =
            owned_lock(&runtime.path().join(APPLICATION_LOCK_FILE), libc::LOCK_SH).unwrap();
        let _inherited_update_fence = lock.try_clone().unwrap();
        let _inherited_legacy_fence = legacy.try_clone().unwrap();
        let guard = UiUpdateGuard {
            lock: Some(lock),
            runtime: runtime.path().into(),
            _legacy_fence: legacy,
            prepared: Vec::new(),
            closed: Vec::new(),
            close: CloseEvidence::default(),
            fallback_executable: None,
            restore_policy: WindowRestorePolicy::Ordinary,
        };
        assert!(WindowLease::acquire_in(runtime.path(), true, None).is_err());
        drop(guard);
        let older = ApplicationLease::acquire_in(runtime.path()).unwrap();
        assert!(WindowLease::acquire_in(runtime.path(), true, None).is_err());
        drop(older);
        assert!(WindowLease::acquire_in(runtime.path(), true, None).is_ok());
    }

    #[test]
    fn one_window_veto_cancels_every_prepared_window_before_any_close() {
        let runtime = tempdir().unwrap();
        let lock = owned_lock(
            &runtime
                .path()
                .join(format!("{APPLICATION_LOCK_FILE}.update")),
            libc::LOCK_EX | libc::LOCK_NB,
        )
        .unwrap();
        let legacy =
            owned_lock(&runtime.path().join(APPLICATION_LOCK_FILE), libc::LOCK_SH).unwrap();
        let mut workers = Vec::new();
        for (slot, veto) in [(PRIMARY_WINDOW, false), ("window-2", true)] {
            let lease =
                owned_lock(&runtime.path().join(slot_lock_name(slot)), libc::LOCK_EX).unwrap();
            let listener =
                crate::descriptor::bind(runtime.path().join(slot_socket_name(slot))).unwrap();
            workers.push(std::thread::spawn(move || {
                let _lease = lease;
                let mut actions = Vec::new();
                for _ in 0..2 {
                    let (stream, _) = crate::descriptor::accept(&listener).unwrap();
                    let action = read_capped_line(&stream).unwrap();
                    let response = if veto && action == "update-prepare" {
                        "error: unsaved editor"
                    } else {
                        "ok"
                    };
                    writeln!(&stream, "{response}").unwrap();
                    actions.push(action);
                }
                actions
            }));
        }
        let mut guard = UiUpdateGuard {
            lock: Some(lock),
            _legacy_fence: legacy,
            runtime: runtime.path().into(),
            prepared: Vec::new(),
            closed: Vec::new(),
            close: CloseEvidence::default(),
            fallback_executable: None,
            restore_policy: WindowRestorePolicy::Ordinary,
        };
        assert!(
            guard
                .prepare_and_close_windows(Duration::from_secs(5))
                .unwrap_err()
                .to_string()
                .contains("unsaved editor")
        );
        drop(guard);
        for worker in workers {
            assert_eq!(worker.join().unwrap(), ["update-prepare", "update-cancel"]);
        }
    }

    #[test]
    fn source_inspection_veto_cancels_all_prepared_windows_before_commit() {
        let runtime = tempdir().unwrap();
        let lock = owned_lock(
            &runtime
                .path()
                .join(format!("{APPLICATION_LOCK_FILE}.update")),
            libc::LOCK_EX | libc::LOCK_NB,
        )
        .unwrap();
        let legacy =
            owned_lock(&runtime.path().join(APPLICATION_LOCK_FILE), libc::LOCK_SH).unwrap();
        let mut workers = Vec::new();
        for slot in [PRIMARY_WINDOW, "window-2"] {
            let lease =
                owned_lock(&runtime.path().join(slot_lock_name(slot)), libc::LOCK_EX).unwrap();
            let listener =
                crate::descriptor::bind(runtime.path().join(slot_socket_name(slot))).unwrap();
            listener.set_nonblocking(true).unwrap();
            let (finished, completion) = std::sync::mpsc::sync_channel(1);
            let worker = std::thread::spawn(move || {
                let _lease = lease;
                let mut actions = Vec::new();
                for _ in 0..2 {
                    let deadline = std::time::Instant::now() + Duration::from_secs(5);
                    let stream = loop {
                        match crate::descriptor::accept(&listener) {
                            Ok((stream, _)) => break stream,
                            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                                assert!(
                                    std::time::Instant::now() < deadline,
                                    "window request was not received"
                                );
                                std::thread::sleep(Duration::from_millis(5));
                            }
                            Err(error) => panic!("window accept: {error}"),
                        }
                    };
                    stream
                        .set_read_timeout(Some(Duration::from_secs(1)))
                        .unwrap();
                    stream
                        .set_write_timeout(Some(Duration::from_secs(1)))
                        .unwrap();
                    actions.push(read_capped_line(&stream).unwrap());
                    writeln!(&stream, "ok").unwrap();
                }
                finished.send(actions).unwrap();
            });
            workers.push((worker, completion));
        }
        let mut guard = UiUpdateGuard {
            lock: Some(lock),
            _legacy_fence: legacy,
            runtime: runtime.path().into(),
            prepared: vec![],
            closed: vec![],
            close: CloseEvidence::default(),
            fallback_executable: None,
            restore_policy: WindowRestorePolicy::Ordinary,
        };
        let error = guard
            .prepare_and_close_windows_with_preflight(Duration::from_secs(5), |guard| {
                assert_eq!(guard.prepared.len(), 2);
                assert!(guard.closed.is_empty());
                Err(io::Error::other("saved native pane has no exact migration"))
            })
            .unwrap_err();
        assert!(error.to_string().contains("saved native pane"));
        assert!(guard.closed.is_empty());
        drop(guard);
        for (worker, completion) in workers {
            assert_eq!(
                completion.recv_timeout(Duration::from_secs(6)).unwrap(),
                ["update-prepare", "update-cancel"]
            );
            worker.join().unwrap();
        }
    }

    #[test]
    fn relaunch_closed_windows_cancels_open_prepared_windows_and_preserves_their_leases() {
        let runtime = tempdir().unwrap();
        let lock = owned_lock(
            &runtime
                .path()
                .join(format!("{APPLICATION_LOCK_FILE}.update")),
            libc::LOCK_EX | libc::LOCK_NB,
        )
        .unwrap();
        let legacy =
            owned_lock(&runtime.path().join(APPLICATION_LOCK_FILE), libc::LOCK_SH).unwrap();
        let mut leases = Vec::new();
        let mut workers = Vec::new();
        for slot in [PRIMARY_WINDOW, "window-2"] {
            leases.push(
                owned_lock(&runtime.path().join(slot_lock_name(slot)), libc::LOCK_EX).unwrap(),
            );
            let listener =
                crate::descriptor::bind(runtime.path().join(slot_socket_name(slot))).unwrap();
            listener.set_nonblocking(true).unwrap();
            workers.push(std::thread::spawn(move || {
                let mut actions = Vec::new();
                for _ in 0..2 {
                    let deadline = std::time::Instant::now() + Duration::from_secs(5);
                    let stream = loop {
                        match crate::descriptor::accept(&listener) {
                            Ok((stream, _)) => break stream,
                            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                                assert!(
                                    std::time::Instant::now() < deadline,
                                    "prepared window was not cancelled"
                                );
                                std::thread::sleep(Duration::from_millis(5));
                            }
                            Err(error) => panic!("window accept: {error}"),
                        }
                    };
                    stream
                        .set_read_timeout(Some(Duration::from_secs(1)))
                        .unwrap();
                    stream
                        .set_write_timeout(Some(Duration::from_secs(1)))
                        .unwrap();
                    actions.push(read_capped_line(&stream).unwrap());
                    writeln!(&stream, "ok").unwrap();
                }
                actions
            }));
        }
        let mut guard = UiUpdateGuard {
            lock: Some(lock),
            runtime: runtime.path().into(),
            _legacy_fence: legacy,
            prepared: Vec::new(),
            closed: Vec::new(),
            close: CloseEvidence::default(),
            fallback_executable: None,
            restore_policy: WindowRestorePolicy::Ordinary,
        };
        let slots = guard.prepare_windows(Duration::from_secs(5)).unwrap();
        assert_eq!(slots.len(), 2);
        // A cancelled stop prompt and a failure before commit both arrive here:
        // the original windows are still running and must simply unfreeze.
        guard
            .relaunch_closed_windows(&runtime.path().join("must-not-launch"))
            .unwrap();
        for worker in workers {
            assert_eq!(worker.join().unwrap(), ["update-prepare", "update-cancel"]);
        }
        assert_eq!(running_window_slots(runtime.path()).unwrap(), slots);
        for slot in &slots {
            assert!(
                owned_lock(
                    &runtime.path().join(slot_lock_name(slot)),
                    libc::LOCK_EX | libc::LOCK_NB,
                )
                .is_err(),
                "the original window lost its lease"
            );
        }
        assert!(
            owned_lock(
                &runtime
                    .path()
                    .join(format!("{APPLICATION_LOCK_FILE}.update")),
                libc::LOCK_EX | libc::LOCK_NB,
            )
            .is_ok(),
            "the cancelled update retained the launch fence"
        );
        drop(leases);
    }

    #[test]
    fn one_process_lease_guards_the_shared_session_store() {
        let runtime = tempdir().unwrap();
        let first = ApplicationLease::acquire_in(runtime.path()).unwrap();

        assert!(matches!(
            ApplicationLease::acquire_in(runtime.path()),
            Err(ApplicationLeaseError::AlreadyRunning)
        ));

        drop(first);
        ApplicationLease::acquire_in(runtime.path()).unwrap();
    }

    #[test]
    fn application_lease_rejects_a_symlinked_lock() {
        let runtime = tempdir().unwrap();
        let target = runtime.path().join("target");
        File::create(&target).unwrap();
        symlink(&target, runtime.path().join(APPLICATION_LOCK_FILE)).unwrap();

        assert!(ApplicationLease::acquire_in(runtime.path()).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn legacy_ui_detection_ignores_unrelated_process_names() {
        let proc_root = tempdir().unwrap();
        let legacy = proc_root.path().join("4294967294");
        fs::create_dir(&legacy).unwrap();
        fs::write(legacy.join("comm"), "unrelated\n").unwrap();
        assert!(!legacy_ui_process_running(proc_root.path()).unwrap());

        fs::write(legacy.join("comm"), "cagents-ui\n").unwrap();
        fs::write(
            legacy.join("cmdline"),
            "/old/cagents-ui\0--window\0primary\0",
        )
        .unwrap();
        let mut fields = ["0"; 18];
        fields[0] = "S";
        fields[1] = "1";
        fields[17] = "1";
        let stat = |fields: &[&str]| format!("4294967294 (cagents-ui) {}", fields.join(" "));
        fs::write(legacy.join("stat"), stat(&fields)).unwrap();
        assert!(legacy_ui_process_running(proc_root.path()).unwrap());
        fs::write(legacy.join("comm"), "cagents-ui").unwrap();
        assert!(legacy_ui_process_running(proc_root.path()).unwrap());
        for state in ["Z", "X"] {
            fields[0] = state;
            fs::write(legacy.join("stat"), stat(&fields)).unwrap();
            assert!(!legacy_ui_process_running(proc_root.path()).unwrap());
        }
        fields[17] = "2";
        fs::write(legacy.join("stat"), stat(&fields)).unwrap();
        assert!(legacy_ui_process_running(proc_root.path()).unwrap());
        for mode in HELPER_MODES {
            fs::write(
                legacy.join("cmdline"),
                format!("/old/cagents-ui\0{mode}\0payload\0"),
            )
            .unwrap();
            assert!(!legacy_ui_process_running(proc_root.path()).unwrap());
        }
        fs::write(
            legacy.join("cmdline"),
            "/old/cagents-ui\0--window\0primary\0",
        )
        .unwrap();
        assert!(legacy_ui_process_running(proc_root.path()).unwrap());
        // A helper flag is only a mode in first position.
        fs::write(
            legacy.join("cmdline"),
            "/old/cagents-ui\0--window\0--startup-update\0",
        )
        .unwrap();
        assert!(legacy_ui_process_running(proc_root.path()).unwrap());
        // Arguments that cannot be read are not evidence of a helper.
        fs::remove_file(legacy.join("cmdline")).unwrap();
        fs::create_dir(legacy.join("cmdline")).unwrap();
        assert!(legacy_ui_process_running(proc_root.path()).unwrap());
        fs::remove_dir(legacy.join("cmdline")).unwrap();
        // A process that exited after its name was read is gone.
        assert!(!legacy_ui_process_running(proc_root.path()).unwrap());
        fs::write(legacy.join("stat"), "malformed").unwrap();
        assert!(legacy_ui_process_running(proc_root.path()).is_err());
        fs::remove_file(legacy.join("stat")).unwrap();
        assert!(!legacy_ui_process_running(proc_root.path()).unwrap());
    }

    #[test]
    fn relaunch_failure_reads_once_per_reason_without_the_handshake_prefix() {
        let same = format!("{UI_LAUNCH_RECOVERY_INCOMPLETE_PREFIX}the service stopped");
        assert_eq!(
            relaunch_failure(2, &[("primary", same.clone()), ("window-2", same.clone())]),
            "The service stopped"
        );
        // Windows that opened are not reported as stopped.
        assert_eq!(
            relaunch_failure(3, &[("window-2", same.clone()), ("window-3", same.clone())]),
            "window-2, window-3: The service stopped"
        );
        assert_eq!(
            relaunch_failure(
                2,
                &[("primary", same), ("window-2", "no display".to_owned())]
            ),
            "primary: The service stopped; window-2: No display"
        );
    }

    #[test]
    fn installed_peer_ui_requires_the_shared_lease_marker() {
        let peer = tempdir().unwrap();
        assert!(!peer_ui_predates_lease(peer.path()));

        File::create(peer.path().join("cagents-ui")).unwrap();
        assert!(peer_ui_predates_lease(peer.path()));

        File::create(peer.path().join(LEASE_MARKER_FILE)).unwrap();
        assert!(!peer_ui_predates_lease(peer.path()));
    }

    #[cfg(any(debug_assertions, feature = "development"))]
    #[test]
    fn debug_and_explicit_development_builds_use_development_namespaces() {
        assert_eq!(
            (
                NAME,
                APPLICATION_ID,
                APPLICATION_NAME,
                STORAGE_NAME,
                RUNTIME_SUBDIRECTORY,
                APPLICATION_LOCK_FILE,
                ACTIVATION_SOCKET_FILE,
            ),
            (
                "development",
                "dev.cagents.Cagents.Development",
                "cagents (Development)",
                "cagents-development",
                "cagents-development",
                "cagents-development-ui.lock",
                "cagents-development-ui.activate",
            )
        );
    }

    #[test]
    fn private_editor_companion_uses_only_fixed_owned_desktop_context() {
        let root = tempfile::tempdir().unwrap();
        let daemon = root.path().join("cagentsd");
        assert_eq!(
            notification_daemon_application(&daemon, false).unwrap(),
            crate::notifications::Application::Cagents
        );
        assert!(notification_daemon_application(&daemon, true).is_err());
        let editor = root.path().join("ceditor");
        fs::write(&editor, "fixture executable").unwrap();
        fs::set_permissions(&editor, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            notification_daemon_application(&daemon, true).unwrap(),
            crate::notifications::Application::Ceditor
        );
        let ui = root.path().join("cagents-ui");
        fs::write(&ui, "fixture executable").unwrap();
        fs::set_permissions(&ui, fs::Permissions::from_mode(0o777)).unwrap();
        assert_eq!(
            notification_daemon_application(&daemon, true).unwrap(),
            crate::notifications::Application::Ceditor
        );
        fs::set_permissions(&ui, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            notification_daemon_application(&daemon, false).unwrap(),
            crate::notifications::Application::Cagents
        );
        let expected = if cfg!(feature = "development") {
            crate::notifications::Application::Ceditor
        } else {
            crate::notifications::Application::Cagents
        };
        assert_eq!(
            notification_daemon_application(&daemon, true).unwrap(),
            expected
        );
        let marker = root.path().join(CEDITOR_COMPANIONS_MARKER);
        fs::write(&marker, CEDITOR_COMPANIONS_CONTENT).unwrap();
        fs::set_permissions(&marker, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            notification_daemon_application(&daemon, false).unwrap(),
            crate::notifications::Application::Ceditor
        );
        fs::set_permissions(&marker, fs::Permissions::from_mode(0o666)).unwrap();
        assert!(notification_daemon_application(&daemon, false).is_err());
        fs::set_permissions(&marker, fs::Permissions::from_mode(0o644)).unwrap();
        fs::write(&marker, "unrecognized context").unwrap();
        assert!(notification_daemon_application(&daemon, false).is_err());
    }

    #[test]
    fn only_the_current_managed_editor_can_start_its_daemon() {
        let root = tempfile::tempdir().unwrap();
        let prefix = root.path();
        fs::write(
            prefix.join(".cagents-install-root"),
            "cagents install root\n",
        )
        .unwrap();
        let old = prefix.join("versions/old/bin");
        let new = prefix.join("versions/new/bin");
        let private = prefix.join("lib/ceditor/releases/build.123/bin");
        for bin in [&old, &new, &private] {
            fs::create_dir_all(bin).unwrap();
            for binary in ["ceditor", "cagents", "cagentsd"] {
                fs::write(bin.join(binary), "fixture executable").unwrap();
            }
        }
        for bin in [&old, &new] {
            fs::write(bin.join("cagents-ui"), "fixture executable").unwrap();
        }
        let current = prefix.join("current");
        symlink("versions/old", &current).unwrap();
        assert!(validate_editor_daemon_version(&old.join("ceditor")).is_ok());
        fs::remove_file(&current).unwrap();
        symlink("versions/new", &current).unwrap();

        assert!(validate_editor_daemon_version(&new.join("ceditor")).is_ok());
        assert!(validate_editor_daemon_version(&private.join("ceditor")).is_ok());
        for binary in ["ceditor", "cagentsd"] {
            let error = validate_editor_daemon_version(&old.join(binary)).unwrap_err();
            assert!(error.to_string().contains("Reopen Ceditor"));
        }
    }

    #[test]
    fn notification_launch_resolves_private_siblings_then_safe_installed_shells() {
        let temporary = tempfile::tempdir().unwrap();
        // Resolution answers canonical paths, which differ from the temporary
        // one where that path crosses a link, as on Darwin.
        let root = fs::canonicalize(temporary.path()).unwrap();
        let sibling = root.join("private/ceditor");
        let daemon = sibling.with_file_name("cagentsd");
        let installed = root.join("bin/ceditor");
        fs::create_dir_all(sibling.parent().unwrap()).unwrap();
        fs::create_dir_all(installed.parent().unwrap()).unwrap();
        fs::write(&installed, "installed").unwrap();
        fs::set_permissions(&installed, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            resolve_notification_launch(Product::Editor, &daemon, [installed.clone()]).unwrap(),
            installed
        );
        fs::write(&sibling, "matched").unwrap();
        fs::set_permissions(&sibling, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            resolve_notification_launch(Product::Editor, &daemon, [installed.clone()]).unwrap(),
            sibling
        );
        fs::set_permissions(&sibling, fs::Permissions::from_mode(0o777)).unwrap();
        fs::set_permissions(&installed, fs::Permissions::from_mode(0o666)).unwrap();
        assert!(
            resolve_notification_launch(
                Product::Editor,
                &daemon,
                [installed, PathBuf::from("ceditor")],
            )
            .is_err()
        );
    }

    #[test]
    fn notification_launch_uses_managed_editor_launcher_instead_of_daemon_sibling() {
        let root = tempfile::tempdir().unwrap();
        let prefix = root.path();
        fs::write(
            prefix.join(".cagents-install-root"),
            "cagents install root\n",
        )
        .unwrap();
        let bin = prefix.join("versions/older/bin");
        fs::create_dir_all(&bin).unwrap();
        let launcher = prefix.join(".ceditor-launcher");
        let daemon = bin.join("cagentsd");
        let installed = prefix.join("ceditor-from-path");
        for executable in ["cagents", "cagents-ui", "ceditor", "cagentsd"] {
            fs::write(bin.join(executable), "fixture executable").unwrap();
        }
        for path in [bin.join("ceditor"), launcher.clone(), installed.clone()] {
            fs::write(&path, "fixture executable").unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }

        assert_eq!(
            resolve_notification_launch(Product::Editor, &daemon, [installed.clone()]).unwrap(),
            launcher
        );
        fs::remove_file(&launcher).unwrap();
        assert_eq!(
            resolve_notification_launch(Product::Editor, &daemon, [installed.clone()]).unwrap(),
            installed
        );
    }

    #[cfg(feature = "ui")]
    #[test]
    fn editor_activation_supports_isolated_runtime_and_full_window_name() {
        use crate::notifications::{Application, Destination};
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let destination = Destination {
            application: Application::Ceditor,
            window: "w".repeat(40),
        };
        destination.validate().unwrap();
        // The longest runtime directory whose socket path, separator and
        // terminating NUL still fit this platform's sun_path.
        // SAFETY: sockaddr_un is plain data, valid when zeroed.
        let address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        let sun_path = address.sun_path.len();
        let longest = sun_path - 1 - 1 - destination_socket_name(&destination).len();
        let padding = longest - root.path().as_os_str().len() - 1;
        let runtime = root.path().join("r".repeat(padding));
        fs::create_dir(&runtime).unwrap();
        let (sender, receiver) = async_channel::bounded(1);
        let listener = UiActivationListener::bind_named(
            &runtime,
            destination_socket_name(&destination),
            sender,
        )
        .unwrap();
        assert!(
            activate_socket_with_token(
                &runtime,
                destination_socket_name(&destination),
                Some("editor-token"),
            )
            .unwrap()
        );
        assert_eq!(
            receiver.recv_blocking().unwrap().token.as_deref(),
            Some("editor-token")
        );
        drop(listener);
        assert!(
            !activate_socket_with_token(&runtime, destination_socket_name(&destination), None,)
                .unwrap()
        );
    }

    /// Darwin's runtime directory leaves too little of a Unix socket address
    /// for a window or editor named by a UUID, so a socket past that limit is
    /// still bound at its full path, private, and reachable.
    #[cfg(feature = "ui")]
    #[test]
    fn activation_sockets_longer_than_a_unix_address_bind_and_answer() {
        use crate::notifications::{Application, Destination};
        use std::os::unix::fs::{FileTypeExt, PermissionsExt};
        let root = tempdir().unwrap();
        let runtime = root.path().join("r".repeat(120));
        fs::create_dir(&runtime).unwrap();
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
        let destination = Destination {
            application: Application::Ceditor,
            window: "w".repeat(40),
        };
        let socket = destination_socket_name(&destination);
        assert!(!crate::descriptor::socket_fits(&runtime.join(&socket)));
        let (sender, receiver) = async_channel::bounded(1);
        let listener = UiActivationListener::bind_named(&runtime, socket.clone(), sender).unwrap();
        let bound = fs::symlink_metadata(runtime.join(&socket)).unwrap();
        assert!(bound.file_type().is_socket());
        assert_eq!(bound.permissions().mode() & 0o777, 0o600);
        assert!(activate_socket_with_token(&runtime, socket.clone(), Some("token")).unwrap());
        assert_eq!(
            receiver.recv_blocking().unwrap().token.as_deref(),
            Some("token")
        );
        drop(listener);
        // The serve thread holds the only sender, so a closed channel shows
        // that dropping the listener reached it at the long path and joined it.
        assert!(receiver.is_closed());
        assert!(!runtime.join(&socket).exists());
        assert!(!activate_socket_with_token(&runtime, socket, None).unwrap());
    }

    #[cfg(feature = "ui")]
    #[test]
    fn notification_application_destinations_use_distinct_real_sockets() {
        use crate::notifications::{Application, Destination};
        let runtime = tempdir().unwrap();
        let agents = Destination {
            application: Application::Cagents,
            window: "review".into(),
        };
        let editor = Destination {
            application: Application::Ceditor,
            window: "review".into(),
        };
        let (agents_sender, agents_receiver) = async_channel::bounded(1);
        let (editor_sender, editor_receiver) = async_channel::bounded(1);
        let _agents = UiActivationListener::bind_named(
            runtime.path(),
            destination_socket_name(&agents),
            agents_sender,
        )
        .unwrap();
        let _editor = UiActivationListener::bind_named(
            runtime.path(),
            destination_socket_name(&editor),
            editor_sender,
        )
        .unwrap();
        for destination in [&agents, &editor] {
            let bound =
                fs::symlink_metadata(runtime.path().join(destination_socket_name(destination)))
                    .unwrap();
            assert_eq!(bound.mode() & 0o777, 0o600);
        }
        assert!(
            activate_socket_with_token(
                runtime.path(),
                destination_socket_name(&editor),
                Some("editor-token")
            )
            .unwrap()
        );
        assert_eq!(
            editor_receiver.recv_blocking().unwrap().token.as_deref(),
            Some("editor-token")
        );
        assert!(agents_receiver.try_recv().is_err());
        assert!(
            activate_socket_with_token(
                runtime.path(),
                destination_socket_name(&agents),
                Some("agents-token")
            )
            .unwrap()
        );
        assert_eq!(
            agents_receiver.recv_blocking().unwrap().token.as_deref(),
            Some("agents-token")
        );
        assert!(editor_receiver.try_recv().is_err());
    }

    #[cfg(feature = "ui")]
    #[test]
    fn session_activation_delivers_the_originating_windows_token() {
        let runtime = tempdir().unwrap();
        let (sender, receiver) = async_channel::unbounded();
        let _listener = UiActivationListener::bind_in(runtime.path(), sender).unwrap();
        let session = crate::model::TerminalId::new();
        assert!(
            activate_window_session_in(
                runtime.path(),
                PRIMARY_WINDOW,
                session,
                Some("click-token")
            )
            .unwrap()
        );
        let activation = receiver.recv_blocking().unwrap();
        assert_eq!(activation.session, Some(session));
        assert_eq!(activation.token.as_deref(), Some("click-token"));
        assert!(activation.update.is_none());
        assert!(activate_window_session_in(runtime.path(), PRIMARY_WINDOW, session, None).unwrap());
        let activation = receiver.recv_blocking().unwrap();
        assert_eq!(activation.session, Some(session));
        assert_eq!(activation.token, None);
    }

    #[test]
    fn local_session_links_exclude_device_window_namespaces() {
        assert!(window_matches_selected_device(PRIMARY_WINDOW).unwrap());
        assert!(window_matches_selected_device("window-2").unwrap());
        assert!(!window_matches_selected_device("device-0123456789abcdef").unwrap());
    }

    #[cfg(feature = "ui")]
    #[test]
    fn activation_request_parses_focus_tokens_and_rejects_noise() {
        assert!(matches!(
            parse_activation_request("activate").unwrap(),
            ActivationRequest::Activate(None)
        ));
        assert!(matches!(
            parse_activation_request("activate wayland-token").unwrap(),
            ActivationRequest::Activate(Some(token)) if token == "wayland-token"
        ));
        let session = crate::model::TerminalId::new();
        assert!(
            matches!(parse_activation_request(&format!("session {session}")).unwrap(), ActivationRequest::Session(id, None) if id == session)
        );
        assert!(parse_activation_request("session invalid").is_err());
        assert!(
            matches!(parse_activation_request(&format!("session {session} wayland-token")).unwrap(), ActivationRequest::Session(id, Some(token)) if id == session && token == "wayland-token")
        );
        assert!(parse_activation_request(&format!("session {session} ")).is_err());
        assert!(parse_activation_request(&format!("session {session} token\nnoise")).is_err());
        assert!(matches!(
            parse_activation_request("shutdown").unwrap(),
            ActivationRequest::Shutdown
        ));
        assert!(parse_activation_request("open").is_err());
        assert!(parse_activation_request("activate ").is_err());
        #[cfg(target_os = "macos")]
        {
            assert!(matches!(
                parse_activation_request("update-ready").unwrap(),
                ActivationRequest::UpdateReady
            ));
            assert!(parse_activation_request("update-ready extra").is_err());
        }
    }

    #[cfg(all(feature = "ui", target_os = "linux"))]
    #[test]
    fn activation_socket_rechecks_the_window_without_blocking_focus() {
        let runtime = tempdir().unwrap();
        let (sender, events) = async_channel::unbounded();
        let _listener = UiActivationListener::bind_in(runtime.path(), sender).unwrap();
        let socket = runtime.path().join(ACTIVATION_SOCKET_FILE);
        let mut stream = UnixStream::connect(&socket).unwrap();
        let job = uuid::Uuid::new_v4();
        writeln!(stream, "update-recheck {job}").unwrap();

        let activation = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(async {
                tokio::time::timeout(Duration::from_secs(3), events.recv())
                    .await
                    .unwrap()
                    .unwrap()
            });
        let request = activation.update.unwrap();
        // The app's save can take time. Another invocation can still focus it.
        assert!(activate_running_ui_in(runtime.path()).unwrap());
        assert!(events.try_recv().unwrap().update.is_none());
        assert_eq!(request.action, UiUpdateAction::Recheck(job));
        request.answer_recheck(Ok(Some("one saved pane needs attention")));
        let notes =
            crate::control::read_ui_launch_handshake(&mut stream, Duration::from_secs(3)).unwrap();
        assert_eq!(notes.as_deref(), Some("one saved pane needs attention"));
    }

    #[cfg(feature = "ui")]
    #[test]
    fn activation_socket_focuses_a_running_listener() {
        let runtime = tempdir().unwrap();
        let (sender, receiver) = async_channel::unbounded();
        let _listener = UiActivationListener::bind_in(runtime.path(), sender).unwrap();

        assert!(activate_running_ui_in(runtime.path()).unwrap());
        let activation = receiver.recv_blocking().unwrap();
        assert_eq!(activation.token, None);

        let mut stream = UnixStream::connect(runtime.path().join(ACTIVATION_SOCKET_FILE)).unwrap();
        writeln!(stream, "activate wayland-token").unwrap();
        assert_eq!(read_capped_line(&stream).unwrap(), "ok");
        let activation = receiver.recv_blocking().unwrap();
        assert_eq!(activation.token.as_deref(), Some("wayland-token"));
    }

    #[cfg(feature = "ui")]
    #[test]
    fn activation_is_not_acknowledged_once_the_window_stops_listening() {
        let runtime = tempdir().unwrap();
        let (sender, receiver) = async_channel::unbounded::<UiActivation>();
        let _listener = UiActivationListener::bind_in(runtime.path(), sender).unwrap();
        drop(receiver);

        // "ok" makes `cagents ui` skip spawning a window, so it must never be
        // written for an activation no window can act on.
        assert!(!activate_running_ui_in(runtime.path()).unwrap());
    }

    /// An exiting window closes its receiver while it still holds a clone;
    /// its activations must then be refused, never acknowledged.
    #[cfg(feature = "ui")]
    #[test]
    fn activation_is_refused_once_an_exiting_window_closes_its_receiver() {
        let runtime = tempdir().unwrap();
        let (sender, receiver) = async_channel::unbounded::<UiActivation>();
        let _listener = UiActivationListener::bind_in(runtime.path(), sender).unwrap();
        assert!(activate_running_ui_in(runtime.path()).unwrap());
        assert!(receiver.recv_blocking().is_ok());

        receiver.close();

        assert!(!activate_running_ui_in(runtime.path()).unwrap());
    }

    #[cfg(feature = "ui")]
    #[test]
    fn activation_replaces_a_stale_socket_and_rejects_a_symlink() {
        let runtime = tempdir().unwrap();
        let leftover =
            crate::descriptor::bind(runtime.path().join(ACTIVATION_SOCKET_FILE)).unwrap();
        drop(leftover);
        let (sender, receiver) = async_channel::unbounded();
        let _listener = UiActivationListener::bind_in(runtime.path(), sender).unwrap();
        assert!(activate_running_ui_in(runtime.path()).unwrap());
        assert_eq!(receiver.recv_blocking().unwrap().token, None);

        let runtime = tempdir().unwrap();
        let target = runtime.path().join("target");
        File::create(&target).unwrap();
        symlink(&target, runtime.path().join(ACTIVATION_SOCKET_FILE)).unwrap();
        let (sender, _receiver) = async_channel::unbounded();
        assert!(UiActivationListener::bind_in(runtime.path(), sender).is_err());
    }

    #[test]
    fn activation_is_absent_when_no_ui_is_listening() {
        let runtime = tempdir().unwrap();
        assert!(!activate_running_ui_in(runtime.path()).unwrap());
    }

    #[cfg(not(any(debug_assertions, feature = "development")))]
    #[test]
    fn optimized_builds_without_development_feature_use_production_namespaces() {
        let application_id = if cfg!(feature = "full") {
            "dev.cagents.Cagents"
        } else {
            "dev.cagents.Cagents.Browserless"
        };
        assert_eq!(
            (
                NAME,
                APPLICATION_ID,
                APPLICATION_NAME,
                STORAGE_NAME,
                RUNTIME_SUBDIRECTORY,
                APPLICATION_LOCK_FILE,
                ACTIVATION_SOCKET_FILE,
            ),
            (
                "production",
                application_id,
                "cagents",
                "cagents",
                "cagents",
                "cagents-ui.lock",
                "cagents-ui.activate",
            )
        );
    }
}

#[cfg(all(test, feature = "ui"))]
mod startup_update_tests {
    use super::*;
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
            sweep_dead_device_files_in(runtime.path(), Duration::ZERO).unwrap(),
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
