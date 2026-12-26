//! Own window preparation for a synchronous external installation. Installation
//! and rollback remain the shell installer's transaction; this layer only owns
//! its launch fence and reopening the exact slots that were saved.
use std::{
    ffi::OsString,
    fs::File,
    io::{self, Read, Write},
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd},
        unix::{
            fs::{FileTypeExt, MetadataExt},
            process::CommandExt,
        },
    },
    path::Path,
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

use crate::instance::UiUpdateGuard;

mod companions;
pub use companions::EditorCompanion;
pub(crate) use companions::{editor_companions, trusted_executable_owner};

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceInspectionRequest {
    pub protocol: u16,
    pub proof: Option<crate::model::HostSessionProof>,
    pub require_resumable: bool,
    #[serde(default)]
    pub reconcile_retained: bool,
}

pub(crate) fn preflight_source_panes(
    guard: &UiUpdateGuard,
    proof: Option<crate::model::HostSessionProof>,
    require_resumable: bool,
) -> io::Result<crate::update::source_inspection::SourceInspection> {
    crate::update::inspect_source_panes(guard, proof, require_resumable).map_err(io::Error::other)
}

const RESULT_FD_ENV: &str = "CAGENTS_INSTALL_RESULT_FD";
const OWNER_CLI_ENV: &str = "CAGENTS_INSTALL_OWNER_CLI";
/// Names the Linux daemon the installer is starting while it holds the launch fence.
pub const INSTALL_CANDIDATE_DAEMON_ENV: &str = "CAGENTS_INSTALL_CANDIDATE_DAEMON";
#[cfg(target_os = "linux")]
pub(crate) const INSTALL_CANDIDATE_DAEMON_HELP: &str =
    "Installer handoff: CAGENTS_INSTALL_CANDIDATE_DAEMON";
pub(crate) const PUBLICATION_FD_ENV: &str = "CAGENTS_INSTALL_PUBLICATION_FD";
const DEFERRED_RECEIPT: &[u8] = b"{\"version\":1,\"preserve_previous_ui\":true}\n";

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    version: u32,
    preserve_previous_ui: bool,
}

/// The inner installer publishes routing before switching `current`, while
/// the coordinator still holds the exact old UI executable path. This is not
/// a success receipt: shell status independently decides transaction success.
pub fn record_deferred(stage: Option<(&Path, &Path)>) -> io::Result<()> {
    if let Some((prefix, version_root)) = stage {
        crate::instance::validate_stage_guard()?;
        record_staged_owner(prefix, version_root)?;
    } else {
        crate::instance::validate_install_guard()?;
    }
    write_receipt()
}

/// Tells the coordinator that the running windows keep their own UI. It is
/// written before `current` changes, while the caller still holds the guard.
fn write_receipt() -> io::Result<()> {
    let fd = std::env::var(RESULT_FD_ENV).ok().and_then(|value| value.parse::<i32>().ok())
        .filter(|fd| *fd >= 3).ok_or_else(|| io::Error::other("this update requires an external installer coordinator to defer background service replacement"))?;
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags == -1 || flags & libc::O_ACCMODE != libc::O_WRONLY {
        return Err(io::Error::other("installer result pipe is unavailable"));
    }
    // SAFETY: F_GETFL verified the open descriptor; duplicate without owning
    // or closing the inherited descriptor used by the installer.
    let mut file = File::from(unsafe { BorrowedFd::borrow_raw(fd) }.try_clone_to_owned()?);
    let metadata = file.metadata()?;
    if !metadata.file_type().is_fifo()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
    {
        return Err(io::Error::other("installer result pipe is not private"));
    }
    file.write_all(DEFERRED_RECEIPT)
}

struct ResultPipe {
    reader: File,
    writer: File,
}

impl ResultPipe {
    fn new() -> io::Result<Self> {
        let (reader, writer) = crate::descriptor::pipe(true)?;
        let (reader, mut writer) = (File::from(reader), File::from(writer));
        if matches!(writer.as_raw_fd(), 197 | 198) {
            // These slots belong to UI/worker leases. Keep our descriptor
            // outside them before the child installs its launch-fence lease.
            let fd = unsafe { libc::fcntl(writer.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 200) };
            if fd == -1 {
                return Err(io::Error::last_os_error());
            }
            writer = unsafe { File::from_raw_fd(fd) };
        }
        Ok(Self { reader, writer })
    }

    fn deferred(&mut self) -> io::Result<bool> {
        let mut bytes = [0; 256];
        let length = match self.reader.read(&mut bytes) {
            Ok(length) => length,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(false),
            Err(error) => return Err(error),
        };
        if length == 0 {
            return Ok(false);
        }
        let receipt: Receipt =
            serde_json::from_slice(&bytes[..length]).map_err(io::Error::other)?;
        if receipt.version != 1 || !receipt.preserve_previous_ui {
            return Err(io::Error::other(
                "installer returned an unsupported routing receipt",
            ));
        }
        Ok(true)
    }
}

/// Installer assets and authority are scoped to the update transaction. A
/// long-lived process must not pass stale paths or an unbacked FD marker to
/// hosted terminals and their future installer invocations.
pub fn sanitize_child_environment(command: &mut Command) {
    for name in [
        crate::instance::INSTALL_GUARD_ENV,
        INSTALL_CANDIDATE_DAEMON_ENV,
        crate::instance::DAEMON_FENCE_ENV,
        crate::daemon::lease_handoff::DAEMON_LEASE_ENV,
        crate::upgrade::recovery::RECOVERY_FD_ENV,
        RESULT_FD_ENV,
        PUBLICATION_FD_ENV,
        crate::update::recovery::CENSUS_ENV,
        crate::update::recovery::OUTCOME_ENV,
        OWNER_CLI_ENV,
        crate::install::REPLACED_CURRENT_ENV,
        "CAGENTS_ARCHIVE",
        "CAGENTS_CHECKSUMS",
        "CAGENTS_REPOSITORY",
    ] {
        command.env_remove(name);
    }
    #[cfg(target_os = "macos")]
    command.env_remove(crate::instance::ui_startup::SOCKET_ENV);
}

static CANCELLED: AtomicBool = AtomicBool::new(false);

extern "C" fn cancel(_: libc::c_int) {
    CANCELLED.store(true, Ordering::Relaxed);
}

struct Signals(Vec<(libc::c_int, libc::sigaction)>);

impl Signals {
    fn install() -> io::Result<Self> {
        CANCELLED.store(false, Ordering::Relaxed);
        let mut signals = Self(Vec::new());
        for (signal, handler) in [
            (libc::SIGINT, cancel as *const () as usize),
            (libc::SIGTERM, cancel as *const () as usize),
            // Ignored SIGCHLD survives exec. Keep the unreaped child as our
            // process-group identity until bounded cleanup has completed.
            (libc::SIGCHLD, libc::SIG_DFL),
        ] {
            // SAFETY: zero initialization plus an empty mask forms a valid
            // sigaction; handlers only store a lock-free atomic flag.
            unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                let mut previous = std::mem::zeroed();
                libc::sigemptyset(&mut action.sa_mask);
                action.sa_sigaction = handler;
                if libc::sigaction(signal, &action, &mut previous) == -1 {
                    return Err(io::Error::last_os_error());
                }
                signals.0.push((signal, previous));
            }
        }
        Ok(signals)
    }
}

impl Drop for Signals {
    fn drop(&mut self) {
        for (signal, previous) in self.0.iter().rev() {
            // SAFETY: restore the exact dispositions saved on installation.
            unsafe { libc::sigaction(*signal, previous, std::ptr::null_mut()) };
        }
    }
}

pub enum InstallMode {
    Replace,
    Stage,
    Publish,
}

/// The command links and LaunchAgent are per account. Serialize their
/// publishers even when the caller uses a private application runtime. Keep
/// the lock outside the installed tree and any data that uninstall purges.
#[cfg(target_os = "macos")]
pub(crate) fn reserve_darwin_publication() -> io::Result<File> {
    crate::instance::owned_lock(&darwin_publication_path()?, libc::LOCK_EX | libc::LOCK_NB)
        .map(crate::instance::OwnedLock::into_file)
}

/// Starting a new update must not recreate its journal during an uninstall
/// that has already removed the old worker lock's directory entry.
#[cfg(target_os = "macos")]
pub(crate) fn admit_darwin_update_start() -> io::Result<crate::instance::OwnedLock> {
    crate::instance::owned_lock(&darwin_publication_path()?, libc::LOCK_EX | libc::LOCK_NB)
}

#[cfg(target_os = "macos")]
pub(crate) fn verify_darwin_publication(file: &File) -> io::Result<()> {
    crate::flock::verify_inherited_exclusive_at(file, &darwin_publication_path()?)
}

#[cfg(target_os = "macos")]
fn darwin_publication_path() -> io::Result<std::path::PathBuf> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(path) = std::env::var_os(crate::test_fixture::DARWIN_PUBLICATION_LOCK) {
        return Ok(path.into());
    }
    // XDG_RUNTIME_DIR may name the parent of the default runtime. Keep this
    // inode beside the whole runtime tree so neither spelling can purge it.
    Ok(crate::instance::darwin_runtime_base()?.with_file_name("cagents.install-publication.lock"))
}

/// Inherited runtime leases exempt the staged target from the selected-image
/// check. Their mutations still serialize with account publication.
#[doc(hidden)]
#[cfg(target_os = "macos")]
pub fn admit_darwin_inherited_state_access() -> io::Result<crate::instance::OwnedLock> {
    crate::instance::owned_lock(&darwin_publication_path()?, libc::LOCK_SH | libc::LOCK_NB).map_err(
        |error| {
            if error.kind() == io::ErrorKind::WouldBlock {
                io::Error::new(error.kind(), crate::instance::UpdateInProgress)
            } else {
                error
            }
        },
    )
}

/// Check whether `version_root` matches one of the admitted links beneath
/// `prefix`. Cold starts admit only `current`; authenticated trials and
/// rollbacks also admit `next` and `previous` while `current` still points to
/// the prior version.
#[cfg(any(target_os = "macos", test))]
fn installed_version_matches(
    prefix: &Path,
    version_root: &Path,
    allow_trial_links: bool,
) -> io::Result<bool> {
    let selected = std::fs::canonicalize(prefix.join("current"))?;
    if selected == version_root {
        return Ok(true);
    }
    if !allow_trial_links {
        return Ok(false);
    }
    for link in ["next", "previous"] {
        match std::fs::canonicalize(prefix.join(link)) {
            Ok(target) if target == version_root => return Ok(true),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(false)
}

#[cfg(target_os = "macos")]
fn admit_darwin_installed_access(
    allow_trial_links: bool,
) -> io::Result<Option<crate::instance::OwnedLock>> {
    let executable = crate::process::current_executable()?;
    let installed = installed_version_root(&executable).is_some()
        || std::env::current_exe().is_ok_and(|path| installed_version_root(&path).is_some());
    let lock = admit_darwin_inherited_state_access()?;
    crate::update::admit_darwin_saved_state(&executable).map_err(|error| match error {
        crate::update::UpdateError::Busy => {
            io::Error::new(io::ErrorKind::WouldBlock, crate::instance::UpdateInProgress)
        }
        error => io::Error::other(error),
    })?;
    if !installed {
        return Ok(Some(lock));
    }
    let layout = crate::update::locate(&executable).map_err(io::Error::other)?;
    let named = std::fs::metadata(&executable)?;
    let mapped = crate::process::mapped_region_identity(
        std::process::id(),
        admit_darwin_installed_access as *const () as usize as u64,
    )?;
    if !installed_version_matches(&layout.prefix, &layout.version_root, allow_trial_links)?
        || (named.dev(), named.ino()) != mapped
    {
        return Err(io::Error::other(
            "The installed build changed before startup. Open cagents again to start the selected build.",
        ));
    }
    Ok(Some(lock))
}

/// Serialize ordinary access to production state with offline publication.
/// Installed processes also prove they are running the selected executable.
/// The caller retains admission until it acquires its own state claim.
#[doc(hidden)]
#[cfg(target_os = "macos")]
pub fn admit_darwin_state_access() -> io::Result<Option<crate::instance::OwnedLock>> {
    admit_darwin_installed_access(false)
}

/// Serialize an authenticated supervised trial or window takeover with offline
/// publication. Enforces saved-state admission, mapped binary identity, and
/// that the binary belongs to `current`, `next`, or `previous`.
#[doc(hidden)]
#[cfg(target_os = "macos")]
pub fn admit_darwin_trial_state_access() -> io::Result<Option<crate::instance::OwnedLock>> {
    admit_darwin_installed_access(true)
}

#[cfg(target_os = "macos")]
pub(crate) fn inherit_darwin_publication(
    command: &mut Command,
    publication: &File,
) -> io::Result<()> {
    let inherited = publication.try_clone()?;
    command.env(PUBLICATION_FD_ENV, inherited.as_raw_fd().to_string());
    // SAFETY: the closure holds the cloned File. The hook clears
    // close-on-exec only on the child's copy of the descriptor.
    unsafe {
        command.pre_exec(move || {
            if libc::fcntl(inherited.as_raw_fd(), libc::F_SETFD, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub(crate) fn inherited_darwin_publication() -> io::Result<Option<(File, i32)>> {
    let Some(value) = std::env::var_os(PUBLICATION_FD_ENV) else {
        return Ok(None);
    };
    let fd = value
        .to_str()
        .and_then(|value| value.parse::<i32>().ok())
        .filter(|fd| *fd >= 3)
        .ok_or_else(|| io::Error::other("invalid inherited publication fence descriptor"))?;
    // SAFETY: check the inherited descriptor before borrowing. The verifier
    // owns no other handle that could close its original descriptor.
    if unsafe { libc::fcntl(fd, libc::F_GETFD) } == -1 {
        return Err(io::Error::last_os_error());
    }
    let file = File::from(unsafe { BorrowedFd::borrow_raw(fd) }.try_clone_to_owned()?);
    verify_darwin_publication(&file)?;
    Ok(Some((file, fd)))
}

pub fn verify_publication() -> io::Result<()> {
    crate::instance::validate_install_guard()?;
    #[cfg(target_os = "macos")]
    {
        let _publication = inherited_darwin_publication()?
            .ok_or_else(|| io::Error::other("installer has no inherited publication fence"))?;
        crate::instance::state_claim::require_idle_for_installation()?;
        crate::update::retire_completed_activation().map_err(io::Error::other)?;
    }
    Ok(())
}

pub fn run(
    prefix: &Path,
    installer: &Path,
    arguments: &[OsString],
    mode: InstallMode,
) -> io::Result<()> {
    if !prefix.is_absolute() {
        return Err(io::Error::other("installation prefix must be absolute"));
    }
    let script = File::open(installer)?;
    if !script.metadata()?.is_file() {
        return Err(io::Error::other(
            "installer must be a readable regular file",
        ));
    }
    let _signals = Signals::install()?;
    let executable = prefix.join("current/bin/cagents-ui");
    let mut guard = UiUpdateGuard::acquire()?;
    if matches!(mode, InstallMode::Publish) {
        if guard.has_running_windows()? {
            return Err(io::Error::other(
                "quit cagents before publishing the installation",
            ));
        }
        let mut command = installer_command(&script, arguments, &guard, None, None)?;
        #[cfg(target_os = "macos")]
        let _publication = {
            // The publishing shell may outlive this coordinator. It holds
            // the launch, publication, and any existing worker fence until
            // it has finished mutating the installation.
            let publication = reserve_darwin_publication()?;
            inherit_darwin_publication(&mut command, &publication)?;
            let publication_job = match std::fs::symlink_metadata(prefix.join(".update/lock")) {
                Ok(_) => Some(
                    crate::update::exclude_update_jobs(prefix)
                        .map_err(|error| match error {
                            crate::update::UpdateError::Busy => io::Error::new(
                                io::ErrorKind::WouldBlock,
                                "Finish or cancel the cagents update before running the installer",
                            ),
                            error => io::Error::other(error),
                        })?
                        .into_file(),
                ),
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => return Err(error),
            };
            if let Some(job) = &publication_job {
                let fd = job.as_raw_fd();
                // SAFETY: the parent retains the validated descriptor through
                // spawn; the publishing shell inherits the same description.
                unsafe {
                    command.pre_exec(move || {
                        if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                            return Err(io::Error::last_os_error());
                        }
                        Ok(())
                    });
                }
            }
            (publication, publication_job)
        };
        let published = execute(&mut command);
        guard.leave_launch_fence_with_successor();
        return published;
    }
    let stage_only = matches!(mode, InstallMode::Stage);
    let owner_bin = crate::daemon::running_executable()
        .map_err(io::Error::other)?
        .map(|executable| running_owner_bin(prefix, &executable))
        .transpose()?;
    let previous_executable = owner_bin
        .as_ref()
        .map(|bin| bin.join("cagents-ui"))
        .or_else(|| executable.canonicalize().ok());
    if let Some(previous) = &previous_executable {
        guard.set_fallback_executable(previous.clone());
    } else if guard.has_running_windows()? {
        return Err(io::Error::other(
            "close the running application before installing into a new prefix; no previous UI exists there to restore on failure",
        ));
    }
    let slots = if stage_only {
        Vec::new()
    } else {
        guard.prepare_and_close_windows_with_preflight(Duration::from_secs(45), |guard| {
            preflight_source_panes(
                guard,
                None,
                arguments
                    .iter()
                    .any(|argument| argument == "--restart-daemon"),
            )
            .map(|_| ())
        })?
    };
    let mut result = ResultPipe::new()?;
    let mut command = installer_command(
        &script,
        arguments,
        &guard,
        Some(&result.writer),
        owner_bin.as_deref(),
    )?;
    let installed = execute(&mut command);
    let deferred = result.deferred()?;
    if stage_only {
        // No window has been prepared: releasing this guard only releases the
        // launch fence, on success, failure and cancellation alike.
        drop(guard);
        return installed.and_then(|()| {
            if deferred {
                Ok(())
            } else {
                Err(io::Error::other(
                    "staging installer did not record deferred ownership",
                ))
            }
        });
    }
    let reopen = if deferred && !slots.is_empty() {
        previous_executable.as_ref().ok_or_else(|| {
            io::Error::other("deferred installation has no previous UI executable")
        })?
    } else {
        &executable
    };
    let reopened = guard.relaunch_windows(&slots, reopen);
    match (installed, reopened) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) => Err(io::Error::other(format!("{error}; saved windows reopened"))),
        (Ok(()), Err(error)) => Err(io::Error::other(format!(
            "installation finished, but reopening windows failed: {error}"
        ))),
        (Err(error), Err(reopen)) => Err(io::Error::other(format!(
            "{error}; reopening the current installation also failed: {reopen}"
        ))),
    }
}

/// Run a private script from the inherited open file. Its launch-fence copy
/// remains live while it publishes, including if the coordinator is killed.
fn installer_command(
    script: &File,
    arguments: &[OsString],
    guard: &UiUpdateGuard,
    result_writer: Option<&File>,
    owner_bin: Option<&Path>,
) -> io::Result<Command> {
    let fd = script.as_raw_fd();
    let result_fd = result_writer.map(AsRawFd::as_raw_fd);
    let mut command = Command::new("sh");
    // Darwin's /dev/fd/N duplicates the descriptor and shares its offset.
    // The script starts at zero and cannot reopen $0 to start over.
    command
        .arg(crate::descriptor::inherited_file_path(fd))
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .process_group(0);
    if let Some(result_fd) = result_fd {
        command.env(RESULT_FD_ENV, result_fd.to_string());
    } else {
        sanitize_child_environment(&mut command);
    }
    if let Some(bin) = owner_bin {
        command.env(
            OWNER_CLI_ENV,
            bin.join(crate::companion::Product::Cli.file_name()),
        );
    } else {
        command.env_remove(OWNER_CLI_ENV);
    }
    guard.inherit_for_install(&mut command)?;
    // SAFETY: the script and optional result writer remain open through wait.
    unsafe {
        command.pre_exec(move || {
            for fd in [Some(fd), result_fd].into_iter().flatten() {
                if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    Ok(command)
}

const STAGED_OWNER: &str = ".deferred-owner.json";

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct StagedOwner {
    version: u32,
    owner_version: Option<String>,
    #[serde(default)]
    daemon_compatible: bool,
    #[serde(default)]
    candidate_protocol: u16,
}

fn compatible_owner() -> io::Result<bool> {
    let socket = crate::terminal_ipc::daemon_socket_path()?;
    let Ok(client) = crate::control::ControlClient::connect(&socket) else {
        return Ok(false);
    };
    crate::daemon::replacement_owner(&socket, client.proof()).map_err(io::Error::other)?;
    Ok(true)
}

/// The runtime owner a staged transaction must preserve: the daemon's matched
/// set, or that of the live windows when no daemon runs. Both must agree, and
/// the daemon must be the one the coordinator observed (`OWNER_CLI_ENV`) and
/// stay the same throughout. `pinned` runs while that daemon identity is held.
fn stage_owner<T>(
    prefix: &Path,
    pinned: impl FnOnce(Option<&Path>) -> io::Result<T>,
) -> io::Result<(Option<std::path::PathBuf>, T)> {
    let owner = crate::daemon::running_executable()
        .map_err(io::Error::other)?
        .map(|exe| running_owner_bin(prefix, &exe))
        .transpose()?;
    let supplied = std::env::var_os(OWNER_CLI_ENV).map(std::path::PathBuf::from);
    let expected = owner.as_ref().map(|bin| bin.join("cagents"));
    if supplied != expected {
        return Err(io::Error::other(
            "background service ownership changed while staging; installation was not changed",
        ));
    }
    let pinned = pinned(owner.as_deref())?;
    let after = crate::daemon::running_executable()
        .map_err(io::Error::other)?
        .map(|exe| running_owner_bin(prefix, &exe))
        .transpose()?;
    if after != owner {
        return Err(io::Error::other(
            "background service ownership changed during compatibility verification; installation was not changed",
        ));
    }
    let windows = crate::instance::verified_staged_windows()?;
    let window_owner = window_owner_bin(prefix, &windows)?;
    if owner
        .as_ref()
        .zip(window_owner.as_ref())
        .is_some_and(|(daemon, ui)| daemon != ui)
    {
        return Err(io::Error::other(
            "background service does not match the live window while staging",
        ));
    }
    let after_windows = crate::daemon::running_executable()
        .map_err(io::Error::other)?
        .map(|exe| running_owner_bin(prefix, &exe))
        .transpose()?;
    if after_windows != owner {
        return Err(io::Error::other(
            "background service ownership changed while verifying live windows",
        ));
    }
    Ok((owner.or(window_owner), pinned))
}

/// The version directory name of an authenticated owner's `bin`.
fn owner_version(bin: &Path) -> io::Result<&str> {
    bin.parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .ok_or_else(|| io::Error::other("background service version path is not UTF-8"))
}

fn record_staged_owner(prefix: &Path, version_root: &Path) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let layout =
        crate::update::locate(&version_root.join("bin/cagents")).map_err(io::Error::other)?;
    if layout.prefix != prefix.canonicalize()?
        || layout.version_root != version_root.canonicalize()?
    {
        return Err(io::Error::other(
            "staged candidate belongs to another installation",
        ));
    }
    layout.validated_programs().map_err(io::Error::other)?;
    // A compatible candidate can attach to the preserved daemon, including
    // after an older installed updater completes its reviewed UI handoff.
    // Authenticate both the handshake proof and the kernel socket owner.
    let (owner, daemon_compatible) =
        stage_owner(prefix, |daemon| Ok(daemon.is_some() && compatible_owner()?))?;
    let owner_version = owner
        .as_deref()
        .map(owner_version)
        .transpose()?
        .map(str::to_owned);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(version_root.join(STAGED_OWNER))?;
    serde_json::to_writer(
        &mut file,
        &StagedOwner {
            version: 1,
            owner_version,
            daemon_compatible,
            candidate_protocol: crate::terminal_ipc::PROTOCOL_VERSION,
        },
    )
    .map_err(io::Error::other)?;
    file.write_all(b"\n")?;
    file.sync_all()
}

/// Serves an already installed version under the staging guard, without
/// publishing files, closing windows, or touching the daemon.
///
/// Selecting the live runtime owner's own tree withdraws a staged offer: the
/// windows then run what `current` serves. Any other tree must carry the marker
/// its own candidate recorded when it was staged over that same owner, so that
/// selecting it again restores exactly the routing staging established; this
/// coordinator never rewrites a marker it could not have produced. Every tree
/// and marker is kept. With no runtime owner nothing can be routed, and any
/// complete tree of this installation other than an unverified candidate may
/// be served.
pub fn select_staged(
    prefix: &Path,
    version_root: &Path,
    expected_current: &Path,
) -> io::Result<()> {
    crate::instance::validate_stage_guard()?;
    #[cfg(target_os = "macos")]
    let _publication = match inherited_darwin_publication()? {
        Some((file, _)) => file,
        None => reserve_darwin_publication()?,
    };
    #[cfg(target_os = "macos")]
    crate::update::retire_completed_activation().map_err(io::Error::other)?;
    let prefix = prefix.canonicalize()?;
    if std::fs::read_link(prefix.join("current"))? != expected_current {
        return Err(io::Error::other(
            "current installation changed while preparing the selection; installation was not changed",
        ));
    }
    let target = selectable_root(&prefix, version_root)?;
    // Obsolete routing may be ignored, but a present marker must be valid.
    let marker = read_staged_owner(&target)?;
    // The installer removes its candidate markers once it verifies a
    // publication. Check them here even when a routing marker is present.
    let unverified = crate::update::is_unverified_candidate(&target);
    let _jobs = crate::update::exclude_update_jobs(&prefix).map_err(|error| match error {
        crate::update::UpdateError::Busy => io::Error::other(
            "an application update is in progress; finish or cancel it, then retry; installation was not changed",
        ),
        error => io::Error::other(error),
    })?;
    // A Prepared checkpoint is an interrupted daemon handoff whose recovery is
    // bound to the trees that prepared it. With its source stopped no runtime
    // owner remains to route by, and serving another tree could start a
    // daemon that cannot restore those sessions.
    match crate::upgrade::recovery::PendingRecovery::inspect() {
        Ok(None) => (),
        Ok(Some(_)) => {
            return Err(io::Error::other(
                "an interrupted update's recovery is pending; run cagents --no-start daemon status and follow its recovery command first; installation was not changed",
            ));
        }
        Err(error) => {
            return Err(io::Error::other(crate::update::explain_interrupted_update(
                format!(
                    "cannot inspect retained update recovery: {error}; installation was not changed"
                ),
                crate::upgrade::handoff::Phase::Restoring,
                &target.join("bin/cagents"),
                crate::update::Locks::Held,
            )));
        }
    }
    let (owner, daemon_running) = stage_owner(&prefix, |daemon| Ok(daemon.is_some()))?;
    if let Some(bin) = owner.as_deref()
        && bin != target.join("bin")
    {
        let running = owner_version(bin)?;
        let name = target.file_name().unwrap().to_string_lossy();
        let marker = marker
            .filter(|marker| marker.owner_version.as_deref() == Some(running))
            .ok_or_else(|| {
                io::Error::other(format!(
                    "{name} was not staged over the running version {running}; select {running}, or stage a build with --stage-only; installation was not changed",
                ))
            })?;
        // A compatible marker lets the candidate attach to the daemon it was
        // proven against. Without one it would start its own daemon beside the
        // live windows, where staging today would have routed to their owner.
        if marker.daemon_compatible && !daemon_running {
            return Err(io::Error::other(format!(
                "{name} was staged to share the {running} background service, which is no longer running; start the original version's background service before re-selecting {name}; installation was not changed",
            )));
        }
    }
    // The installer leaves these trees for its own revalidation; none was
    // proven ready to serve. Withdrawing to the tree that already runs, or
    // keeping the one already served, publishes nothing new.
    let link = Path::new("versions").join(target.file_name().unwrap());
    if unverified
        && link != expected_current
        && owner.as_deref() != Some(target.join("bin").as_path())
    {
        return Err(io::Error::other(format!(
            "version {} is an update candidate the installer has not verified, or one an earlier cagents release installed through an application update; install that release again to verify it; installation was not changed",
            target.file_name().unwrap().to_string_lossy()
        )));
    }
    write_receipt()?;
    if link == expected_current {
        return Ok(());
    }
    exchange_current(&prefix, &link, expected_current)
}

/// A version directory directly inside this installation's `versions/`, with
/// its own complete executable companion set.
fn selectable_root(prefix: &Path, version_root: &Path) -> io::Result<std::path::PathBuf> {
    let versions = prefix.join("versions");
    let name = version_root
        .file_name()
        .filter(|_| {
            version_root
                .parent()
                .and_then(|parent| parent.canonicalize().ok())
                .is_some_and(|parent| parent == versions)
        })
        .ok_or_else(|| io::Error::other("selected version is not in this installation"))?;
    let target = versions.join(name);
    // `current` names the directory itself; an alias would serve some other
    // tree, possibly of another installation, under this version's name.
    let metadata = std::fs::symlink_metadata(&target).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("version {} is not installed", name.to_string_lossy()),
        )
    })?;
    if !metadata.is_dir() {
        return Err(io::Error::other(format!(
            "version {} is not an installed version directory",
            name.to_string_lossy()
        )));
    }
    let layout = crate::update::locate(&target.join("bin/cagents")).map_err(|error| {
        io::Error::other(format!(
            "version {} is not a complete installation of this prefix: {error}",
            name.to_string_lossy()
        ))
    })?;
    if layout.prefix != prefix || layout.version_root != target {
        return Err(io::Error::other(format!(
            "version {} belongs to another installation",
            name.to_string_lossy()
        )));
    }
    for &name in layout.validated_programs().map_err(io::Error::other)? {
        let executable = target.join("bin").join(name);
        let metadata = std::fs::metadata(&executable)?;
        if executable.canonicalize()? != executable
            || !metadata.is_file()
            || metadata.mode() & 0o111 == 0
        {
            return Err(io::Error::other(format!(
                "version {} does not contain its own executable bin/{name}",
                target.file_name().unwrap().to_string_lossy()
            )));
        }
    }
    Ok(target)
}

/// Exchanges `current` with `link`, retaining the link replaced at that instant.
/// An unexpected link is restored before refusing. Supported writers hold the
/// caller's launch fence; manual filesystem writes outside it are not serialized.
fn exchange_current(prefix: &Path, link: &Path, expected: &Path) -> io::Result<()> {
    CurrentExchange::prepare(prefix, link, expected)?.commit()
}

/// Locks the installation at `prefix` for moving its `current` link to the
/// version in `root`, which has not run, and removes the links that only suit
/// the version it leaves.
pub(crate) fn leave_current(prefix: &Path, root: &Path) -> io::Result<crate::install::Lock> {
    // Whoever holds the lock does for a moment only. Giving up here can leave
    // a failed version selected, with nothing running.
    const PATIENCE: Duration = Duration::from_secs(15);
    let install = crate::install::Install::at(prefix).map_err(io::Error::other)?;
    let lock = install.lock_within(PATIENCE).map_err(io::Error::other)?;
    // Until now the service could delete a version that no link names.
    if !std::fs::symlink_metadata(root).is_ok_and(|root| root.is_dir()) {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{} is no longer installed", root.display()),
        ));
    }
    install.leave_current(&lock).map_err(io::Error::other)?;
    Ok(lock)
}

/// Allocates the replacement pointer while the source is still available.
/// The caller holds the launch fence through prepare and commit.
pub(crate) struct CurrentExchange {
    current: std::path::PathBuf,
    next: std::path::PathBuf,
    expected: std::path::PathBuf,
    link: std::path::PathBuf,
    keep_next: bool,
}

impl CurrentExchange {
    pub(crate) fn prepare(prefix: &Path, link: &Path, expected: &Path) -> io::Result<Self> {
        let current = prefix.join("current");
        if std::fs::read_link(&current)? != expected {
            return Err(io::Error::other(
                "current installation changed independently",
            ));
        }
        let next = prefix.join(format!(".select.{}", uuid::Uuid::new_v4()));
        std::os::unix::fs::symlink(link, &next)?;
        let prepared = Self {
            current,
            next,
            expected: expected.to_owned(),
            link: link.to_owned(),
            keep_next: false,
        };
        // Detect filesystems without atomic exchange before releasing the
        // source. Both test links name the same version.
        let probe = prefix.join(format!(".select-probe.{}", uuid::Uuid::new_v4()));
        std::os::unix::fs::symlink(link, &probe)?;
        let tested = prepared.swap(&probe);
        let cleanup = std::fs::remove_file(&probe);
        tested.and(cleanup)?;
        Ok(prepared)
    }

    fn swap(&self, with: &Path) -> io::Result<()> {
        use std::os::unix::ffi::OsStrExt;
        let from = std::ffi::CString::new(self.next.as_os_str().as_bytes())?;
        let to = std::ffi::CString::new(with.as_os_str().as_bytes())?;
        // SAFETY: both paths are NUL-terminated and outlive the call.
        #[cfg(target_os = "linux")]
        let exchanged = unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                from.as_ptr(),
                libc::AT_FDCWD,
                to.as_ptr(),
                libc::RENAME_EXCHANGE,
            )
        };
        // SAFETY: as above; RENAME_SWAP is Darwin's atomic exchange.
        #[cfg(target_os = "macos")]
        let exchanged = unsafe {
            libc::renameatx_np(
                libc::AT_FDCWD,
                from.as_ptr(),
                libc::AT_FDCWD,
                to.as_ptr(),
                libc::RENAME_SWAP,
            )
        };
        if exchanged == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(crate) fn commit(mut self) -> io::Result<()> {
        if std::fs::read_link(&self.next)? != self.link {
            return Err(io::Error::other(
                "prepared installation pointer changed independently",
            ));
        }
        if std::fs::read_link(&self.current)? != self.expected {
            return Err(io::Error::other(
                "current installation changed independently",
            ));
        }
        let prefix = self.current.parent().unwrap();
        let _lock = leave_current(prefix, &prefix.join(&self.link))?;
        self.swap(&self.current).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!(
                    "cannot atomically switch {}: {error}",
                    self.current.display()
                ),
            )
        })?;
        // The temporary name now holds the previous public pointer.
        if std::fs::read_link(&self.next).ok().as_deref() != Some(self.expected.as_path())
            || std::fs::read_link(&self.current).ok().as_deref() != Some(self.link.as_path())
        {
            return Err(io::Error::other(match self.swap(&self.current) {
                Ok(()) => "current installation changed independently; the link observed during selection was restored".into(),
                Err(error) => {
                    self.keep_next = true;
                    format!(
                        "current installation changed independently, and restoring it failed ({error}); its replaced link is kept at {}",
                        self.next.display()
                    )
                }
            }));
        }
        // The new pointer is serving. A cleanup error cannot undo it.
        if let Err(error) = std::fs::remove_file(&self.next)
            .and_then(|()| File::open(self.current.parent().unwrap()))
            .and_then(|directory| directory.sync_all())
        {
            eprintln!(
                "cagents: selected the installed version; finalizing its pointer failed ({error})"
            );
        }
        Ok(())
    }
}

impl Drop for CurrentExchange {
    fn drop(&mut self) {
        if !self.keep_next {
            let _ = std::fs::remove_file(&self.next);
        }
    }
}

/// A launch can print snapshots or show a notice while an approved update runs.
#[cfg(target_os = "macos")]
pub enum ReadyLaunch<'a> {
    Terminal(&'a mut dyn FnMut(&str)),
    Window(&'a mut dyn FnMut()),
}

#[cfg(target_os = "macos")]
pub(crate) fn allows_darwin_update_resume() -> bool {
    std::env::var_os(crate::agent_execution::AUTHORITY_ENV).is_none()
        && std::env::var_os(crate::instance::INSTALL_GUARD_ENV).is_none()
        && crate::instance::window_launch_restore_policy()
            != crate::instance::WindowRestorePolicy::ExistingOnly
}

/// A marker only selects a complete same-prefix tree while the kernel still
/// identifies that exact daemon or matching live windows as the runtime owner.
/// Recovery can restart only their matched daemon under the launch fence; the
/// marker conveys no authority to stop a daemon, close windows or replace files.
pub fn staged_owner_bin(
    executable: &Path,
    recover: bool,
    #[cfg(target_os = "macos")] ready_launch: Option<ReadyLaunch<'_>>,
) -> io::Result<Option<std::path::PathBuf>> {
    // This is the confirmed successor, holding the exact runtime lease. The
    // old PID in its metadata is expected until HostLease adopts it; routing
    // back through that stopped source would prevent the handoff itself.
    if crate::daemon::lease_handoff::has_inherited_lease()? {
        return Ok(None);
    }
    #[cfg(target_os = "macos")]
    if recover
        && allows_darwin_update_resume()
        && let Some(ready_launch) = ready_launch
        && let Some(bin) =
            crate::update::resume_darwin_update(executable, ready_launch).map_err(|error| {
                match error {
                    crate::update::UpdateError::Io(error) => error,
                    error => io::Error::other(error),
                }
            })?
    {
        return Ok(Some(bin));
    }
    let Some(version_root) = installed_version_root(executable) else {
        return Ok(None);
    };
    let Some(owner) = read_staged_owner(version_root)? else {
        return Ok(None);
    };
    let layout = match crate::update::locate(executable) {
        Ok(layout) => layout,
        // A deferred owner can only belong to an installer-managed tree.
        // Standalone CLI operations on other installs use their normal route.
        Err(crate::update::UpdateError::UnsupportedInstallation) => return Ok(None),
        Err(error) => return Err(io::Error::other(error)),
    };
    if owner.daemon_compatible && owner.candidate_protocol != crate::terminal_ipc::PROTOCOL_VERSION
    {
        return Err(io::Error::other(
            "staged compatibility belongs to another candidate protocol",
        ));
    }
    if owner.daemon_compatible {
        return Ok(None);
    }
    // Shared with every UI launch, exclusive against reviewed update/close.
    // Keep it through synchronous daemon recovery and ownership revalidation.
    let launch = crate::instance::LaunchFence::recovery()?;
    let running = crate::daemon::running_executable().map_err(io::Error::other)?;
    let (windows, _legacy) = if std::env::var_os(crate::instance::INSTALL_GUARD_ENV).is_some() {
        // The reviewed updater also holds the shared legacy fence after all
        // windows close. Authenticate its exact exclusive inherited guard;
        // probing legacy exclusivity here would mistake our coordinator for UI.
        (crate::instance::verified_staged_windows()?, None)
    } else if running.as_deref() == Some(layout.version_root.join("bin/cagentsd").as_path()) {
        let (windows, legacy) = crate::instance::verified_windows_for_daemon(
            &layout.version_root.join("bin/cagentsd"),
        )?;
        (windows, Some(legacy))
    } else {
        (crate::instance::verified_running_windows()?, None)
    };
    let window_bin = window_owner_bin(&layout.prefix, &windows)?;
    if running.as_ref() == Some(&layout.version_root.join("bin/cagentsd")) && windows.is_empty() {
        return Ok(None);
    }
    // A marker from an earlier installation is obsolete once its candidate is
    // itself the live UI owner. This also prevents recursive recovery through
    // an older CLI that once had its own deferred update.
    if window_bin.as_ref() == Some(&layout.version_root.join("bin")) {
        if running
            .as_ref()
            .is_some_and(|exe| exe != &layout.version_root.join("bin/cagentsd"))
        {
            return Err(io::Error::other(
                "background service does not match the live window",
            ));
        }
        return Ok(None);
    }
    if windows.is_empty() && running.is_none() {
        return Ok(None);
    }
    let Some(version) = owner.owner_version else {
        if !windows.is_empty() || running.is_some() {
            return Err(io::Error::other(
                "staged installation has no authenticated previous version; close it through a reviewed handoff",
            ));
        }
        return Ok(None);
    };
    let expected = layout.prefix.join("versions").join(version).join("bin");
    for window in &windows {
        if window.executable != expected.join("cagents-ui") {
            return Err(io::Error::other(
                "live window belongs to another installation version; finish its reviewed handoff",
            ));
        }
    }
    if let Some(executable) = &running {
        let bin = running_owner_bin(&layout.prefix, executable)?;
        if bin == layout.version_root.join("bin") && windows.is_empty() {
            return Ok(None);
        }
        if bin != expected {
            return Err(io::Error::other(
                "background service does not match the deferred runtime owner",
            ));
        }
    }
    if windows.is_empty() && running.is_none() {
        return Ok(None);
    }
    crate::update::locate(&expected.join("cagents")).map_err(staged_layout_error)?;
    // Starting through the old public CLI uses its own protocol and recovery
    // contract.
    if running.is_some() || !recover {
        return Ok(Some(expected));
    }
    restore_window_daemon(&expected, &launch)?;
    if crate::daemon::running_executable().map_err(io::Error::other)?
        != Some(expected.join("cagentsd"))
        || windows
            .iter()
            .any(|window| !window.still_owns_lease().unwrap_or(false))
    {
        return Err(io::Error::other(
            "window or background service ownership changed during recovery",
        ));
    }
    Ok(Some(expected))
}

fn staged_layout_error(error: crate::update::UpdateError) -> io::Error {
    match error {
        crate::update::UpdateError::UnsupportedInstallation => {
            io::Error::other("the deferred runtime owner does not have a complete installation")
        }
        error => io::Error::other(error),
    }
}

fn installed_version_root(executable: &Path) -> Option<&Path> {
    // Anonymous update probes and ordinary development executables have no
    // installation marker. Inspect the layout before opening one.
    let bin = executable
        .parent()
        .filter(|bin| bin.file_name().is_some_and(|name| name == "bin"))?;
    bin.parent().filter(|root| {
        root.parent()
            .and_then(Path::file_name)
            .is_some_and(|name| name == "versions")
    })
}

/// Resolve the live, matched CLI for a scoped Agent command on an installation
/// that selected its legacy staged build early. This route only connects to
/// an existing daemon. A staged marker alone authorizes no delegation.
pub fn staged_agent_owner_cli(executable: &Path) -> io::Result<Option<std::path::PathBuf>> {
    let Some(root) = installed_version_root(executable) else {
        return Ok(None);
    };
    let Some(owner) = read_staged_owner(root)? else {
        return Ok(None);
    };
    let Some(version) = owner.owner_version.filter(|_| !owner.daemon_compatible) else {
        return Ok(None);
    };
    let layout = crate::update::locate(executable).map_err(io::Error::other)?;
    if layout.prefix.join("current").canonicalize()? != layout.version_root {
        return Ok(None);
    }
    let expected = layout.prefix.join("versions").join(version).join("bin");
    let socket = crate::terminal_ipc::local_daemon_socket_path()?;
    let source = crate::update::source::Client::connect(&socket).map_err(io::Error::other)?;
    let protocol = source.protocol();
    // These released CLIs preserve Agent List and Spawn caller authority,
    // including a present but invalid token. General upgrade admission also
    // includes releases that predate those scoped requests.
    if protocol >= crate::terminal_ipc::PROTOCOL_VERSION || !matches!(protocol, 198 | 203) {
        return Ok(None);
    }
    let daemon = source.serving_executable().map_err(io::Error::other)?;
    if running_owner_bin(&layout.prefix, &daemon)? != expected {
        return Ok(None);
    }
    let cli = expected.join("cagents");
    if cli.canonicalize()? != cli {
        return Ok(None);
    }
    let cli_protocol = crate::update::owned_cli_protocol(
        &cli,
        "the serving build's CLI",
        "serving CLI protocol check",
    )
    .map_err(io::Error::other)?;
    if cli_protocol != protocol || source.serving_executable().map_err(io::Error::other)? != daemon
    {
        return Ok(None);
    }
    Ok(Some(cli))
}

/// The ownership marker a staging transaction recorded in `version_root`, if
/// any. It is only private routing evidence; it never conveys authority.
#[cfg(target_os = "macos")]
pub(crate) fn has_staged_owner_marker(version_root: &Path) -> bool {
    !matches!(read_staged_owner(version_root), Ok(None))
}

/// Removes the deferred-owner routing marker once `version_root` itself is
/// selected and serving. Leaving it behind makes [`staged_owner_bin`] reject
/// CLI calls during a later update's trial minute while `current` still names
/// this tree, and keeps [`waits_for_older_windows`] true.
pub fn retire_staged_owner(version_root: &Path) -> io::Result<()> {
    match std::fs::remove_file(version_root.join(STAGED_OWNER)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Whether the version in `version_root` was staged while windows of another
/// one were open that it can't share a daemon with. Those start their own
/// until they close. A marker that can't be read counts as one that says so.
pub(crate) fn waits_for_older_windows(version_root: &Path) -> bool {
    !matches!(
        read_staged_owner(version_root),
        Ok(None
            | Some(StagedOwner {
                daemon_compatible: true,
                ..
            }))
    )
}

fn read_staged_owner(version_root: &Path) -> io::Result<Option<StagedOwner>> {
    use std::os::unix::fs::OpenOptionsExt;
    let marker = version_root.join(STAGED_OWNER);
    let mut file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&marker)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.mode() & 0o077 != 0
        || meta.nlink() != 1
        || meta.len() > 1024
    {
        return Err(io::Error::other(
            "invalid staged installation ownership marker",
        ));
    }
    let owner: StagedOwner = serde_json::from_reader(&mut file).map_err(io::Error::other)?;
    if owner.version != 1 {
        return Err(io::Error::other(
            "unsupported staged installation ownership marker",
        ));
    }
    if owner.owner_version.as_ref().is_some_and(|version| {
        version.is_empty()
            || !matches!(
                (
                    Path::new(version).components().next(),
                    Path::new(version).components().nth(1)
                ),
                (Some(std::path::Component::Normal(_)), None)
            )
    }) {
        return Err(io::Error::other(
            "invalid staged background service version",
        ));
    }
    Ok(Some(owner))
}

pub(crate) fn window_owner_bin(
    prefix: &Path,
    windows: &[crate::instance::VerifiedWindow],
) -> io::Result<Option<std::path::PathBuf>> {
    let prefix = prefix.canonicalize()?;
    let mut owner = None;
    for window in windows {
        if window
            .executable
            .file_name()
            .is_none_or(|name| name != "cagents-ui")
            || !window.still_owns_lease()?
        {
            return Err(io::Error::other(
                "live window identity is not an authenticated UI",
            ));
        }
        let layout = crate::update::locate(&window.executable).map_err(staged_layout_error)?;
        let bin = layout.version_root.join("bin");
        if layout.prefix != prefix || owner.as_ref().is_some_and(|owner| owner != &bin) {
            return Err(io::Error::other(
                "live windows belong to different installation versions",
            ));
        }
        owner = Some(bin);
    }
    Ok(owner)
}

fn restore_window_daemon(bin: &Path, launch: &crate::instance::LaunchFence) -> io::Result<()> {
    let mut command = Command::new(bin.join(crate::companion::Product::Cli.file_name()));
    command
        .args(["daemon", "start"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    sanitize_child_environment(&mut command);
    launch.inherit(&mut command)?;
    wait_daemon_start(&mut command, daemon_start_timeout()?).map_err(|failure| failure.error)
}

/// Capture before spawning: the successor may consume its checkpoint while
/// restoring, but this outer caller must retain the same startup allowance.
pub(crate) fn daemon_start_timeout() -> io::Result<Duration> {
    crate::upgrade::handoff::startup_timeout()
        .map(|timeout| timeout + Duration::from_secs(30))
        .map_err(io::Error::other)
}

/// A startup error distinguishes a proven spawn failure from a command that
/// actually acquired custody. Readiness is never a substitute for its wait.
#[derive(Debug)]
pub(crate) struct DaemonStartError {
    pub(crate) error: io::Error,
    pub(crate) spawned: bool,
}

/// Startup owns restoration, not a disposable download. Crossing its budget
/// remains an error, but this coordinator must stay alive until the ORIGINAL
/// child has actually been waited. A pathological hang can delay it indefinitely;
/// there is no durable background owner after this process exits.
pub(crate) fn wait_daemon_start(
    command: &mut Command,
    timeout: Duration,
) -> Result<(), DaemonStartError> {
    wait_daemon_start_with_progress(command, timeout, || Ok(()))
}

/// Reports once when the startup budget is crossed with the original child
/// still running. Reporting failure cannot unwind child or caller-fence custody.
/// The caller chooses where the command's stdout and stderr go.
pub(crate) fn wait_daemon_start_with_progress(
    command: &mut Command,
    timeout: Duration,
    waiting: impl FnOnce() -> io::Result<()>,
) -> Result<(), DaemonStartError> {
    let deadline = Instant::now() + timeout;
    let mut child = command
        .stdin(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|error| DaemonStartError {
            error,
            spawned: false,
        })?;
    let mut exit_notification = crate::process::identity::child_identity(&child).ok();
    let budget_error = || {
        io::Error::new(
            io::ErrorKind::TimedOut,
            "The matched background service exceeded its startup budget; its original command was retained until its actual wait completed. Check cagents daemon status before retrying",
        )
    };
    loop {
        let (error, overdue) = match child.try_wait() {
            Ok(Some(status)) => {
                return if Instant::now() >= deadline {
                    Err(DaemonStartError {
                        error: budget_error(),
                        spawned: true,
                    })
                } else if status.success() {
                    Ok(())
                } else {
                    Err(DaemonStartError {
                        error: io::Error::other(format!(
                            "The matched background service startup command failed ({status})"
                        )),
                        spawned: true,
                    })
                };
            }
            Ok(None) if Instant::now() < deadline => {
                if let Some(exit) = exit_notification.take()
                    && crate::descriptor::wait_for_activity(
                        exit.as_fd(),
                        libc::POLLIN,
                        Some(deadline),
                    )
                    .is_ok()
                {
                    continue;
                }
                // Preserve the same wait and deadline when the kernel cannot
                // provide this process with an exit notification.
                thread::sleep(Duration::from_millis(25));
                continue;
            }
            Ok(None) => (budget_error(), true),
            Err(error) => (error, false),
        };
        tracing::warn!(
            pid = child.id(),
            "Background service startup result was not confirmed within its budget; retaining the original wait owner"
        );
        // A failed diagnostic (including an unwinding reporter) must not drop
        // the original child or return through the caller's held fences.
        let progress_result = if overdue {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                waiting().map_err(|failure| failure.to_string())
            }))
        } else {
            // A failed try_wait is unconfirmed ownership, not evidence that
            // this allowance elapsed. Preserve its original error and wait.
            Ok(Ok(()))
        };
        let progress_failure = match &progress_result {
            Ok(Ok(())) => None,
            Ok(Err(failure)) => Some(failure.clone()),
            Err(_) => Some("the startup progress reporter panicked".to_owned()),
        };
        let error = match progress_failure {
            Some(failure) => io::Error::new(
                error.kind(),
                format!("{error}; Could not record the waiting status: {failure}"),
            ),
            None => error,
        };
        // Neither a timeout nor an unconfirmed wait permits dropping the
        // original Child. Retry actual wait errors without fabricating success.
        loop {
            match child.wait() {
                Ok(status) => {
                    tracing::debug!(
                        pid = child.id(),
                        success = status.success(),
                        "Original background service startup command was naturally waited"
                    );
                    if let Err(payload) = progress_result {
                        // An arbitrary panic payload may itself panic on Drop.
                        // The short-lived coordinator must still return through
                        // its candidate-recovery routing after the exact reap.
                        std::mem::forget(payload);
                    }
                    return Err(DaemonStartError {
                        error,
                        spawned: true,
                    });
                }
                Err(_) => thread::sleep(Duration::from_millis(25)),
            }
        }
    }
}

fn running_owner_bin(prefix: &Path, executable: &Path) -> io::Result<std::path::PathBuf> {
    let prefix = prefix.canonicalize()?;
    let executable = executable.canonicalize()?;
    let bin = executable.parent().ok_or_else(|| {
        io::Error::other("running background service has no installation directory")
    })?;
    let version = bin
        .parent()
        .ok_or_else(|| io::Error::other("running background service has no version directory"))?;
    if executable.file_name().is_none_or(|name| name != "cagentsd")
        || bin.file_name().is_none_or(|name| name != "bin")
        || version.parent() != Some(prefix.join("versions").as_path())
        // A computer without a screen may have no `cagents-ui`.
        || !bin.join("cagents").is_file()
    {
        return Err(io::Error::other(
            "the running background service belongs to another installation; update from its own installation",
        ));
    }
    Ok(bin.to_owned())
}

fn execute(command: &mut Command) -> io::Result<()> {
    if CANCELLED.load(Ordering::Relaxed) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "installation cancelled before it started",
        ));
    }
    let mut child = command.spawn()?;
    let deadline = Instant::now() + Duration::from_secs(30 * 60);
    loop {
        if let Some(status) = child.try_wait()? {
            return if status.success() {
                Ok(())
            } else {
                Err(io::Error::other(format!("installer failed ({status})")))
            };
        }
        let cancelled = CANCELLED.load(Ordering::Relaxed);
        if cancelled || Instant::now() >= deadline {
            // The unreaped child owns this process group. Give the installer's
            // EXIT/TERM trap time to restore current before the hard bound.
            unsafe {
                libc::kill(-(child.id() as i32), libc::SIGTERM);
            }
            let cleanup = Instant::now() + Duration::from_secs(30);
            while child.try_wait()?.is_none() {
                if Instant::now() >= cleanup {
                    unsafe {
                        libc::kill(-(child.id() as i32), libc::SIGKILL);
                    }
                    let _ = child.wait();
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
            return Err(io::Error::new(
                if cancelled {
                    io::ErrorKind::Interrupted
                } else {
                    io::ErrorKind::TimedOut
                },
                if cancelled {
                    "installation cancelled; inspect its current installation before retrying"
                } else {
                    "installer exceeded its deadline; inspect its current installation before retrying"
                },
            ));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publication_keeps_the_launch_fence_after_coordinator_exit() {
        use std::{ffi::CString, fs, os::unix::ffi::OsStrExt, path::PathBuf};

        const ROLE: &str = "CAGENTS_TEST_INSTALL_PUBLICATION_ROLE";
        const TEST: &str =
            "install_guard::tests::publication_keeps_the_launch_fence_after_coordinator_exit";
        if let Ok(role) = std::env::var(ROLE) {
            match role.as_str() {
                "publish" => {
                    let root = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap());
                    run(
                        &root,
                        &root.join("publish.sh"),
                        &[root.as_os_str().to_owned()],
                        InstallMode::Publish,
                    )
                    .unwrap();
                }
                "excluded" => {
                    let error = UiUpdateGuard::acquire()
                        .err()
                        .expect("launch fence was free");
                    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
                    #[cfg(target_os = "macos")]
                    assert_eq!(
                        reserve_darwin_publication().unwrap_err().kind(),
                        io::ErrorKind::WouldBlock
                    );
                }
                "available" => {
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while let Err(error) = UiUpdateGuard::acquire() {
                        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
                        assert!(Instant::now() < deadline, "{error}");
                        thread::sleep(Duration::from_millis(10));
                    }
                    #[cfg(target_os = "macos")]
                    while let Err(error) = reserve_darwin_publication() {
                        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
                        assert!(Instant::now() < deadline, "{error}");
                        thread::sleep(Duration::from_millis(10));
                    }
                }
                _ => panic!("unexpected test role {role}"),
            }
            return;
        }

        let runtime = tempfile::tempdir().unwrap();
        let root = runtime.path().canonicalize().unwrap();
        let release = root.join("release");
        let fifo = CString::new(release.as_os_str().as_bytes()).unwrap();
        // SAFETY: the FIFO path is in this private test directory.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let mut release = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&release)
            .unwrap();
        fs::write(
            root.join("publish.sh"),
            r#"set -eu
test "${CAGENTS_UI_UPDATE_GUARD_FD:-}" = 197
test -z "${CAGENTS_INSTALL_RESULT_FD+x}"
exec 3< "$1/release"
printf 'ready\n' > "$1/ready"
IFS= read -r released <&3
"#,
        )
        .unwrap();
        let command = |role| {
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args(["--exact", TEST, "--nocapture", "--test-threads=1"])
                .env(ROLE, role)
                .env("XDG_RUNTIME_DIR", &root);
            command
        };
        let mut coordinator = command("publish").spawn().unwrap();
        let ready = Instant::now() + Duration::from_secs(10);
        while !root.join("ready").exists() {
            assert!(coordinator.try_wait().unwrap().is_none());
            if Instant::now() >= ready {
                let _ = coordinator.kill();
                let _ = coordinator.wait();
                panic!("publication shell never reached its guarded step");
            }
            thread::sleep(Duration::from_millis(10));
        }
        let before = command("excluded").output().unwrap();
        coordinator.kill().unwrap();
        coordinator.wait().unwrap();
        let after = command("excluded").output().unwrap();
        release.write_all(b"release\n").unwrap();
        assert!(before.status.success(), "{before:?}");
        assert!(after.status.success(), "{after:?}");
        let available = command("available").output().unwrap();
        assert!(available.status.success(), "{available:?}");
    }

    #[test]
    fn lease_handoff_ordinary_child_receives_no_recovery_authority() {
        if !crate::daemon::isolated_handoff_coordinator() {
            return;
        }
        let file = tempfile::tempfile().unwrap();
        let descriptor = file.as_raw_fd();
        let mut child = Command::new("/bin/sh");
        child
            .args([
                "-c",
                r#"
            test -z "${CAGENTS_UPDATE_RECOVERY_FD+x}" || exit 91
            for fd in 189 193 194 195 196; do
                test ! -e "/proc/self/fd/$fd" || exit 92
            done
        "#,
            ])
            .env("CAGENTS_UPDATE_RECOVERY_FD", "193");
        sanitize_child_environment(&mut child);
        // Model authority slots before the ordinary-child sealing hook. No
        // parent descriptor is remapped, and the isolated coordinator has no
        // concurrent fork that could retain a copied description.
        unsafe {
            child.pre_exec(move || {
                for target in [189, 193, 194, 195, 196] {
                    if libc::dup2(descriptor, target) == -1
                        || libc::fcntl(target, libc::F_SETFD, 0) == -1
                    {
                        return Err(io::Error::last_os_error());
                    }
                }
                crate::daemon::seal_inherited_descriptors()
            });
        }
        assert!(child.status().unwrap().success());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn startup_timeout_retains_the_original_waiter_and_does_not_reap_another_child() {
        use std::{fs, path::PathBuf, process::Child};
        const CHILD_ROOT: &str = "CAGENTS_STARTUP_WAIT_FIXTURE_ROOT";
        fn command(root: &Path, label: &str) -> Command {
            let mut command = Command::new("/usr/bin/python3");
            command.args(["-u", "-c", "import os,pathlib,sys,time\nroot=pathlib.Path(sys.argv[1]); label=sys.argv[2]\nready=root/(label+'-ready.tmp'); ready.write_text(str(os.getpid())); ready.replace(root/(label+'-ready'))\ndeadline=time.monotonic()+10\nwhile not (root/(label+'-release')).exists():\n if time.monotonic()>=deadline: sys.exit(7)\n time.sleep(.005)\n(root/(label+'-finished')).write_text('natural exit')"]);
            command.arg(root).arg(label).current_dir(root);
            command
        }
        if let Some(root) = std::env::var_os(CHILD_ROOT) {
            let root = PathBuf::from(root);
            // Exercise the production helper in a short-lived coordinator. Its
            // final error would normally return directly from process main.
            let failure =
                wait_daemon_start(&mut command(&root, "startup"), Duration::from_millis(10))
                    .unwrap_err();
            assert!(failure.spawned);
            assert_eq!(failure.error.kind(), io::ErrorKind::TimedOut);
            let pid: i32 = fs::read_to_string(root.join("startup-ready"))
                .unwrap()
                .parse()
                .unwrap();
            assert!(
                !Path::new(&format!("/proc/{pid}")).exists(),
                "helper returned before exact child reap"
            );
            fs::write(
                root.join("caller-final-error"),
                b"TimedOut after actual reap",
            )
            .unwrap();
            std::process::exit(1);
        }
        struct OwnedChild {
            child: Child,
            release: PathBuf,
        }
        impl Drop for OwnedChild {
            fn drop(&mut self) {
                let _ = fs::write(&self.release, b"release");
                let _ = self.child.wait();
            }
        }
        let selector = thread::current()
            .name()
            .expect("libtest selector")
            .to_owned();
        let root = tempfile::tempdir().unwrap();
        let mut neighbor = OwnedChild {
            child: command(root.path(), "neighbor").spawn().unwrap(),
            release: root.path().join("neighbor-release"),
        };
        let mut caller = OwnedChild {
            child: Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &selector, "--nocapture", "--test-threads=1"])
                .env(CHILD_ROOT, root.path())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
            release: root.path().join("startup-release"),
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while !root.path().join("startup-ready").exists()
            || !root.path().join("neighbor-ready").exists()
        {
            assert!(
                Instant::now() < deadline,
                "actual dummy children never became ready"
            );
            thread::sleep(Duration::from_millis(5));
        }
        let pid: i32 = fs::read_to_string(root.path().join("startup-ready"))
            .unwrap()
            .parse()
            .unwrap();
        let process = crate::daemon::holder_registry::Process::read(pid).unwrap();
        let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) } as i32;
        assert!(raw >= 0);
        let pinned = unsafe { File::from_raw_fd(raw) };
        // The real caller must remain alive beyond the budget instead of
        // returning its error and abandoning the original startup process.
        thread::sleep(Duration::from_millis(75));
        assert!(caller.child.try_wait().unwrap().is_none());
        assert!(process.is_current());
        let mut readiness = libc::pollfd {
            fd: pinned.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(unsafe { libc::poll(&mut readiness, 1, 0) }, 0);
        assert!(neighbor.child.try_wait().unwrap().is_none());
        assert!(!root.path().join("caller-final-error").exists());
        fs::write(&caller.release, b"natural exit").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(status) = caller.child.try_wait().unwrap() {
                break status;
            }
            assert!(
                Instant::now() < deadline,
                "coordinator did not settle its original child"
            );
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(status.code(), Some(1));
        assert_eq!(
            fs::read(root.path().join("caller-final-error")).unwrap(),
            b"TimedOut after actual reap"
        );
        assert_eq!(
            fs::read_to_string(root.path().join("startup-finished")).unwrap(),
            "natural exit"
        );
        assert!(!process.is_current());
        assert_eq!(unsafe { libc::poll(&mut readiness, 1, 0) }, 1);
        assert_ne!(readiness.revents & libc::POLLIN, 0);
        assert!(
            neighbor.child.try_wait().unwrap().is_none(),
            "startup wait stole or stopped another child"
        );
        fs::write(&neighbor.release, b"natural exit").unwrap();
        assert!(neighbor.child.wait().unwrap().success());
        assert_eq!(
            fs::read_to_string(root.path().join("neighbor-finished")).unwrap(),
            "natural exit"
        );
    }

    #[test]
    fn daemon_start_reports_actual_failure_and_spawn_failure_without_success() {
        wait_daemon_start(&mut Command::new("true"), Duration::from_secs(5)).unwrap();
        let elapsed = wait_daemon_start(&mut Command::new("true"), Duration::ZERO).unwrap_err();
        assert!(elapsed.spawned);
        assert_eq!(elapsed.error.kind(), io::ErrorKind::TimedOut);
        let error =
            wait_daemon_start(&mut Command::new("false"), Duration::from_secs(5)).unwrap_err();
        assert!(error.spawned);
        assert_eq!(error.error.kind(), io::ErrorKind::Other);
        assert_eq!(
            error.error.to_string(),
            "The matched background service startup command failed (exit status: 1)"
        );
        let root = tempfile::tempdir().unwrap();
        let error = wait_daemon_start(
            &mut Command::new(root.path().join("missing-start-command")),
            Duration::from_secs(5),
        )
        .unwrap_err();
        assert!(!error.spawned);
        assert_eq!(error.error.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn selection_replaces_only_the_current_link_it_inspected() {
        let root = tempfile::tempdir().unwrap();
        let prefix = root.path();
        std::fs::create_dir(prefix.join("versions")).unwrap();
        std::fs::write(
            prefix.join(".cagents-install-root"),
            "cagents install root\n",
        )
        .unwrap();
        let current = prefix.join("current");
        for (link, version) in [
            ("current", "old"),
            ("previous", "older"),
            ("next", "waiting"),
        ] {
            let version = Path::new("versions").join(version);
            std::os::unix::fs::symlink(version, prefix.join(link)).unwrap();
        }
        // The service may delete a version nothing names while it is checked.
        let select =
            || exchange_current(prefix, Path::new("versions/new"), Path::new("versions/old"));
        assert_eq!(select().unwrap_err().kind(), io::ErrorKind::NotFound);
        for (link, version) in [("current", "versions/old"), ("next", "versions/waiting")] {
            assert_eq!(
                std::fs::read_link(prefix.join(link)).unwrap(),
                Path::new(version)
            );
        }
        std::fs::create_dir(prefix.join("versions/new")).unwrap();
        select().unwrap();
        assert_eq!(
            std::fs::read_link(&current).unwrap(),
            Path::new("versions/new")
        );
        // They were for the version that was left.
        for link in ["previous", "next"] {
            assert!(std::fs::symlink_metadata(prefix.join(link)).is_err());
        }
        // A link changed before the exchange is restored. Supported writers
        // cannot race the exchange while the caller holds the launch fence.
        let error = exchange_current(
            prefix,
            Path::new("versions/old"),
            Path::new("versions/other"),
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("changed independently"),
            "{error}"
        );
        assert_eq!(
            std::fs::read_link(&current).unwrap(),
            Path::new("versions/new")
        );
        let links = std::fs::read_dir(prefix)
            .unwrap()
            .filter(|entry| entry.as_ref().unwrap().file_type().unwrap().is_symlink())
            .count();
        assert_eq!(links, 1, "no temporary link may remain");
    }

    #[test]
    fn a_local_cli_without_a_managed_install_has_no_staged_owner() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let version = root.path().join("versions/0.2.4+local.fixture");
        let bin = version.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        for file in ["cagents", "cagentsd", "cagents-ui"] {
            std::fs::write(bin.join(file), b"fixture").unwrap();
        }
        let marker = version.join(STAGED_OWNER);
        std::fs::write(
            &marker,
            r#"{"version":1,"owner_version":"0.2.3","daemon_compatible":false,"candidate_protocol":203}"#,
        )
        .unwrap();
        std::fs::set_permissions(&marker, std::fs::Permissions::from_mode(0o600)).unwrap();
        for recover in [false, true] {
            assert_eq!(
                staged_owner_bin(
                    &bin.join("cagents"),
                    recover,
                    #[cfg(target_os = "macos")]
                    None,
                )
                .unwrap(),
                None
            );
        }
        assert!(matches!(
            crate::update::locate(&bin.join("cagents")),
            Err(crate::update::UpdateError::UnsupportedInstallation)
        ));
    }

    #[test]
    fn retiring_a_staged_owner_clears_waiting_for_older_windows() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let version = root.path().join("versions/0.2.20");
        std::fs::create_dir_all(&version).unwrap();
        let marker = version.join(STAGED_OWNER);
        std::fs::write(
            &marker,
            r#"{"version":1,"owner_version":"0.2.19","daemon_compatible":false,"candidate_protocol":332}"#,
        )
        .unwrap();
        std::fs::set_permissions(&marker, std::fs::Permissions::from_mode(0o600)).unwrap();

        assert!(waits_for_older_windows(&version));
        retire_staged_owner(&version).unwrap();
        assert!(!marker.exists());
        assert!(!waits_for_older_windows(&version));
        // Idempotent once the marker is gone.
        retire_staged_owner(&version).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn fifo_staged_owner_marker_refuses_without_waiting_for_a_writer() {
        use std::{
            ffi::CString,
            os::unix::{
                ffi::OsStrExt,
                fs::{OpenOptionsExt, PermissionsExt},
            },
            path::PathBuf,
            sync::mpsc,
        };

        struct MarkerReader {
            _root: tempfile::TempDir,
            marker: PathBuf,
            reader: Option<thread::JoinHandle<()>>,
        }
        impl MarkerReader {
            fn settle(&mut self) -> (io::Result<()>, thread::Result<()>) {
                // RDWR opens this owned FIFO immediately without a peer. It
                // releases the old blocking reader if the prompt check timed
                // out; keep the descriptor and root alive through its join.
                let release = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                    .open(&self.marker);
                let joined = match self.reader.take() {
                    Some(reader) => reader.join(),
                    None => Ok(()),
                };
                (release.map(drop), joined)
            }
        }
        impl Drop for MarkerReader {
            fn drop(&mut self) {
                if self.reader.is_some() {
                    let _ = self.settle();
                }
            }
        }

        let root = tempfile::tempdir().unwrap();
        let marker = root.path().join(STAGED_OWNER);
        let name = CString::new(marker.as_os_str().as_bytes()).unwrap();
        // SAFETY: the NUL-terminated path is inside this owned private root.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        std::fs::set_permissions(&marker, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut owned = MarkerReader {
            _root: root,
            marker,
            reader: None,
        };
        let version_root = owned._root.path().to_owned();
        let (sender, receiver) = mpsc::channel();
        owned.reader = Some(thread::spawn(move || {
            let _ = sender.send(read_staged_owner(&version_root).map(|_| ()));
        }));
        let timely = receiver.recv_timeout(Duration::from_secs(2));
        let (released, joined) = owned.settle();
        released.expect("owned FIFO release descriptor");
        joined.expect("original marker reader joined");
        let error = timely
            .expect("FIFO marker reader must promptly return without a writer")
            .expect_err("a FIFO cannot be an ownership marker");
        assert_eq!(
            error.to_string(),
            "invalid staged installation ownership marker"
        );
    }

    #[test]
    fn selection_requires_every_companion_to_be_its_exact_executable_file() {
        use std::os::unix::fs::PermissionsExt;

        for companion in ["cagents", "cagents-ui", "cagentsd", "cagents-dictate"] {
            for defect in [
                "missing",
                "nonexecutable",
                "external-alias",
                "internal-alias",
            ] {
                let root = tempfile::tempdir().unwrap();
                let prefix = root.path().canonicalize().unwrap();
                let target = prefix.join("versions/0.2.0+local.selected");
                let bin = target.join("bin");
                std::fs::create_dir_all(&bin).unwrap();
                std::fs::write(
                    prefix.join(".cagents-install-root"),
                    "cagents install root\n",
                )
                .unwrap();
                for name in ["cagents", "cagents-ui", "cagentsd", "cagents-dictate"] {
                    let path = bin.join(name);
                    std::fs::write(&path, b"fixture").unwrap();
                    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                        .unwrap();
                }
                assert_eq!(selectable_root(&prefix, &target).unwrap(), target);
                let path = bin.join(companion);
                match defect {
                    "missing" => std::fs::remove_file(&path).unwrap(),
                    "nonexecutable" => {
                        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))
                            .unwrap();
                    }
                    "external-alias" | "internal-alias" => {
                        let other = if defect == "external-alias" {
                            prefix.join("other-executable")
                        } else {
                            bin.join("other-executable")
                        };
                        std::fs::write(&other, b"fixture").unwrap();
                        std::fs::set_permissions(&other, std::fs::Permissions::from_mode(0o755))
                            .unwrap();
                        std::fs::remove_file(&path).unwrap();
                        std::os::unix::fs::symlink(&other, &path).unwrap();
                    }
                    _ => unreachable!(),
                }
                assert!(
                    selectable_root(&prefix, &target).is_err(),
                    "{companion}: {defect}"
                );
            }
        }
    }

    #[test]
    fn selection_still_accepts_a_pre_dictation_local_build() {
        use std::os::unix::fs::OpenOptionsExt;

        let root = tempfile::tempdir().unwrap();
        let prefix = root.path().canonicalize().unwrap();
        let target = prefix.join("versions/0.1.3+local.before");
        let bin = target.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(
            prefix.join(".cagents-install-root"),
            "cagents install root\n",
        )
        .unwrap();
        for name in ["cagents", "cagents-ui", "cagentsd"] {
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o755)
                .open(bin.join(name))
                .unwrap();
        }
        assert_eq!(selectable_root(&prefix, &target).unwrap(), target);
    }

    #[test]
    fn repeated_staging_keeps_the_running_version_even_when_current_is_newer() {
        let temporary = tempfile::tempdir().unwrap();
        // The owner is reported as its canonical path, which differs from
        // the temporary one where that path crosses a link, as on Darwin.
        let root = std::fs::canonicalize(temporary.path()).unwrap();
        let old = root.join("versions/old/bin");
        let staged = root.join("versions/staged/bin");
        for bin in [&old, &staged] {
            std::fs::create_dir_all(bin).unwrap();
            for executable in ["cagents", "cagentsd", "cagents-ui"] {
                std::fs::write(bin.join(executable), "fixture").unwrap();
            }
        }
        std::os::unix::fs::symlink("versions/staged", root.join("current")).unwrap();
        assert_eq!(
            running_owner_bin(&root, &old.join("cagentsd")).unwrap(),
            old
        );
        let unrelated = tempfile::tempdir().unwrap();
        assert!(running_owner_bin(unrelated.path(), &staged.join("cagentsd")).is_err());
    }

    #[test]
    fn installed_version_matches_admits_trial_links_only_when_allowed() {
        let temporary = tempfile::tempdir().unwrap();
        let prefix = std::fs::canonicalize(temporary.path()).unwrap();
        let current = prefix.join("versions/0.2.20");
        let next = prefix.join("versions/0.2.21-deadbeef");
        let previous = prefix.join("versions/0.2.19");
        let unselected = prefix.join("versions/0.2.18");
        for root in [&current, &next, &previous, &unselected] {
            std::fs::create_dir_all(root).unwrap();
        }
        std::os::unix::fs::symlink("versions/0.2.20", prefix.join("current")).unwrap();
        std::os::unix::fs::symlink("versions/0.2.21-deadbeef", prefix.join("next")).unwrap();
        std::os::unix::fs::symlink("versions/0.2.19", prefix.join("previous")).unwrap();

        assert!(installed_version_matches(&prefix, &current, false).unwrap());
        assert!(!installed_version_matches(&prefix, &next, false).unwrap());
        assert!(!installed_version_matches(&prefix, &previous, false).unwrap());
        assert!(!installed_version_matches(&prefix, &unselected, false).unwrap());

        assert!(installed_version_matches(&prefix, &current, true).unwrap());
        assert!(installed_version_matches(&prefix, &next, true).unwrap());
        assert!(installed_version_matches(&prefix, &previous, true).unwrap());
        assert!(!installed_version_matches(&prefix, &unselected, true).unwrap());
    }
}
