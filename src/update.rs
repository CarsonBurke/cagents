//! Explicit, self-managed release updates. Releases are read through public
//! download URLs and trusted only through their signed metadata ([`feed`]);
//! discovery never writes installation state. The detached worker alone may
//! run an installer.
mod cancellation;
mod candidate;
mod confirmation;
#[cfg(target_os = "macos")]
mod cutover;
#[cfg(all(target_os = "macos", feature = "host"))]
pub(crate) use cutover::persist_ready_evidence;
#[cfg(all(target_os = "macos", feature = "host"))]
#[doc(hidden)]
pub use cutover::{
    LiveInventory as CutoverLiveInventory, StartupCheckpoint as CutoverStartupCheckpoint,
    retire_completed_checkpoint as retire_completed_cutover_checkpoint,
    selected_reconnectable_codex, startup_checkpoint as cutover_startup_checkpoint,
    verify_selected_parked_inventory,
};
#[cfg(all(target_os = "macos", feature = "host"))]
pub(crate) use cutover::{Original as ReadyCutoverOriginal, record as record_ready_cutover};
#[cfg(target_os = "macos")]
pub(crate) use cutover::{selected_listener_startup, selected_startup_allowance};
pub mod direct;
pub mod face;
mod feed;
pub use feed::{Source, source};
mod floor;
mod floor_display;
mod floor_prediction;
mod handoff;
use handoff::wait_daemon_stopped;
#[cfg(any(feature = "ui", feature = "host"))]
pub mod held_prompt_history;
pub mod in_flight;
mod installed;
#[cfg(target_os = "linux")]
mod linux_handoff;
#[cfg(all(target_os = "linux", feature = "host"))]
#[doc(hidden)]
pub use linux_handoff::{accept as accept_linux_update_handoff, recorded_outcomes};

#[cfg(target_os = "linux")]
pub use linux_handoff::run_finisher as finish_linux_update_handoff;
#[cfg(all(any(target_os = "linux", target_os = "macos"), feature = "host"))]
mod publication;
#[cfg(all(any(target_os = "linux", target_os = "macos"), feature = "host"))]
#[doc(hidden)]
pub use publication::LocalPublication;

pub use installed::settle_editor_install;
mod pending_recovery;
pub mod progress;
#[cfg(target_os = "macos")]
mod ready_plan;
#[cfg(target_os = "macos")]
pub(crate) use ready_plan::HeldSourceReturn;
#[cfg(target_os = "macos")]
pub(crate) use ready_plan::abandon_claimed as abandon_claimed_darwin_update;
#[cfg(all(target_os = "macos", feature = "host"))]
pub(crate) use ready_plan::admit_held_source_return;
#[cfg(target_os = "macos")]
#[doc(hidden)]
pub use ready_plan::admit_saved_state as admit_darwin_saved_state;
#[cfg(target_os = "macos")]
pub use ready_plan::resume_selected as resume_darwin_update;
#[cfg(all(target_os = "macos", feature = "host"))]
pub(crate) use ready_plan::{admit_ready as admit_shared_ready, admits_parked};
#[cfg(target_os = "macos")]
pub(crate) use ready_plan::{begin_new_job as retire_completed_activation, require_no_activation};

pub mod recovery;
#[cfg(target_os = "macos")]
mod release_stage;
mod resume_census;
mod resume_point;
mod retention;
#[cfg(all(feature = "ui", feature = "development"))]
mod review_fixture;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod takeover;
pub use recovery::TargetRecoveryRequired;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use takeover::{EndedMode, EndedName, Hosted, StayedChat};
#[cfg(target_os = "linux")]
pub use takeover::{
    PACKAGE_UPGRADE_LIMIT, finish_package_upgrade, package_upgrade_waits, run_package_upgrade,
    take_over,
};
/// Only Linux has package managers that put a version over a running one.
#[cfg(not(target_os = "linux"))]
mod no_package_upgrade {
    pub const PACKAGE_UPGRADE_LIMIT: std::time::Duration = std::time::Duration::ZERO;
    pub fn package_upgrade_waits() -> bool {
        false
    }
    pub fn finish_package_upgrade() -> Result<bool, super::UpdateError> {
        Ok(false)
    }
}
#[cfg(not(target_os = "linux"))]
pub use no_package_upgrade::*;
pub mod source;
#[cfg(feature = "host")]
#[doc(hidden)]
pub use file_io::{read_job, read_private, write_state_file};
#[cfg(feature = "host")]
#[doc(hidden)]
pub use resume_point::{latest_records, open_native_history};
mod stuck;
pub use confirmation::{
    Choice as UpdateChoice, Confirmation as UpdateConfirmation, REVIEW_READY, cancel, decide,
};
pub use stuck::settle_for_installer;
#[cfg(test)]
pub(crate) use stuck::settle_for_installer_with;
pub(crate) use stuck::{Locks, explain as explain_interrupted_update};
pub mod impact;
mod review;
pub mod source_inspection;
pub use review::{Recovery, render_review};
mod file_io;
mod terminal_review;
mod windows;
mod worker;
use file_io::*;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub use file_io::{acquire_lock, write_job};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{
            fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use terminal_review::*;
#[cfg(feature = "ui")]
#[doc(hidden)]
pub use windows::PRIVATE_PATHS;
pub use windows::reopen as reopen_update_windows;
pub(crate) use windows::slots_to_reopen;
#[cfg(feature = "ui")]
#[doc(hidden)]
pub use windows::{
    PROBE_ARGUMENT as UI_FIRST_FRAME_PROBE, PROBE_RECEIPT as UI_FIRST_FRAME_RECEIPT,
};
pub use worker::run_worker;
#[allow(unused_imports)]
use worker::*;
pub(crate) use worker::{
    companion_identity, companion_protocol, inspect_source_panes, owned_cli_protocol,
};

use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

const REPOSITORY: &str = "CarsonBurke/cagents";

/// Where the notes of a released version are.
pub fn release_notes(version: &str) -> String {
    format!("https://github.com/{REPOSITORY}/releases/tag/v{version}")
}
const METADATA_LIMIT: u64 = 4 * 1024 * 1024;
const SMALL_ASSET_LIMIT: u64 = 1024 * 1024;
/// Names the failed job whose report someone has put away.
const PUT_ASIDE: &str = "put-aside.json";
const JOB_STATE_LIMIT: u64 = crate::terminal_ipc::MAX_FRAME_BYTES as u64;
const ARCHIVE_LIMIT: u64 = 4 * 1024 * 1024 * 1024;
const WORKER_LOCK_FD: i32 = 198;
const UPDATE_GUARD_WAIT: Duration = Duration::from_secs(5);
const NO_DAEMON_INSTALLED: &str = "The application files are installed. cagents wasn't running, and starts the next time you open it.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Handoff {
    Served,
    /// The old service was killed under what it hosted.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Replaced,
    NoDaemon,
}

/// What an update says once this version serves.
fn updated(job: &UpdateJob) -> String {
    format!("Updated to cagents {}", job.version)
}

struct Completion {
    handoff: Handoff,
    pane_notes: Option<String>,
}

/// SIGINT or SIGTERM to this process while installed, without SA_RESTART.
pub(crate) struct WorkerInterrupt {
    _installed: cancellation::Interrupt,
}

impl WorkerInterrupt {
    pub(crate) fn install() -> io::Result<Self> {
        cancellation::Interrupt::install().map(|installed| Self {
            _installed: installed,
        })
    }
    pub(crate) fn requested() -> bool {
        cancellation::requested()
    }
}

#[derive(Clone, Default)]
pub struct CancellationToken {
    requested: Arc<AtomicBool>,
    marker: Option<PathBuf>,
    terminal_interrupts: bool,
}
impl CancellationToken {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn cancel(&self) {
        self.requested.store(true, Ordering::Relaxed);
    }
    fn for_terminal() -> Self {
        Self {
            terminal_interrupts: true,
            ..Self::default()
        }
    }
    fn cancelled(&self) -> bool {
        (self.terminal_interrupts && cancellation::requested())
            || self.requested.load(Ordering::Relaxed)
            || self.marker.as_ref().is_some_and(|marker| marker.exists())
    }
    fn for_job(state: &Path, job: &str) -> Result<Self, UpdateError> {
        Ok(Self {
            requested: Arc::default(),
            marker: confirmation::cancellation_path(state, job)?,
            terminal_interrupts: false,
        })
    }
}

#[derive(Debug, Error)]
pub enum UpdateError {
    #[error(
        "self-update requires a full user installation made by install.sh; source and OS-package installs must use their original installation method"
    )]
    UnsupportedInstallation,
    #[error("{0}")]
    Invalid(String),
    #[error("No published release of cagents offers in-app updates yet.")]
    NoPublishedRelease,
    #[error("cagents {0} is no longer published. Check for updates again.")]
    Unpublished(String),
    /// What is published as one version is another one, as where a build has to
    /// go to an earlier one first.
    #[error("the release's signed metadata names a different version")]
    OtherVersion,
    #[error("The release server has no asset at {0}.")]
    ReleaseAssetMissing(String),
    #[error("another update is already running")]
    Busy,
    #[error(
        "The daemon is Ready and its original inventory was verified, but the update could not record recovery: {detail}. Run `cagents --no-start daemon status` and `cagents --no-start terminal list`; repair the update-state directory permissions or free disk space before retrying."
    )]
    RecoveryUnrecorded {
        serving: Box<crate::model::HostSessionProof>,
        detail: String,
    },
    #[error(transparent)]
    TargetRecoveryRequired(Box<recovery::TargetRecoveryRequired>),
    #[error("Update cancelled")]
    Cancelled,
    #[error("The update changed before your choice could be applied.")]
    DecisionExpired,
    #[error("The update review already has an answer.")]
    DecisionAlreadySubmitted,
    /// The review was closed, or expired, while something it named had to
    /// be resolved by hand first. Unlike a cancellation, this says what.
    #[error("{}", .0.report())]
    Refused(Box<impact::Refusal>),
    #[error("{0} timed out")]
    Timeout(&'static str),
    /// The release server couldn't be reached, or the connection broke off.
    #[error("{0}")]
    Disconnected(String),
    /// A bounded subprocess exited unsuccessfully. Callers that know the
    /// program, like the release feed's curl, turn its status into words.
    #[error("{operation} failed ({status})")]
    Exited {
        operation: &'static str,
        status: std::process::ExitStatus,
    },
    /// The source daemon refused a request as busy each time it was asked,
    /// before admitting anything. `serving` is the authenticated daemon that
    /// answered, so a receipt can say a daemon is serving.
    #[error("{message}")]
    SourceBusy {
        serving: Box<crate::model::HostSessionProof>,
        message: String,
    },
    #[error("{0}")]
    Io(#[from] io::Error),
    #[error("invalid release metadata: {0}")]
    Json(#[from] serde_json::Error),
    #[error("{operation}; streaming command cleanup is unconfirmed: {cleanup}")]
    Cleanup {
        #[source]
        operation: Box<UpdateError>,
        cleanup: io::Error,
    },
}

impl From<recovery::TargetRecoveryRequired> for UpdateError {
    fn from(required: recovery::TargetRecoveryRequired) -> Self {
        Self::TargetRecoveryRequired(Box::new(required))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Release {
    pub version: String,
    pub url: String,
    /// What changed, from the release's signed metadata (Markdown).
    #[serde(default)]
    pub notes: String,
    /// SHA-256 of the signed metadata this release was read from, so the
    /// worker installs exactly the release the person chose.
    metadata: [u8; 32],
    /// A device update must check the extracted CLI before moving any work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    required_protocol: Option<u16>,
    archive: Asset,
    checksums: Asset,
    installer: Asset,
    /// Whether it was found as a nightly. For the window that found it alone:
    /// the job reads the release again and compares it with the one chosen.
    #[serde(skip)]
    pub nightly: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct Asset {
    name: String,
    size: u64,
    sha256: [u8; 32],
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum UpdateState {
    Unsupported {
        reason: String,
    },
    Current {
        version: String,
    },
    Available {
        release: Box<Release>,
    },
    /// A newer release that this platform installs only by running its
    /// installer again: `command` runs that release's installer.
    InstallerAvailable {
        release: Box<Release>,
        command: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum UpdatePhase {
    Starting,
    Downloading,
    Verifying,
    AwaitingConfirmation,
    WaitingForIdle,
    ClosingWindows,
    Installing,
    Complete,
    Failed,
    Cancelled,
}

impl UpdatePhase {
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Complete | Self::Failed | Self::Cancelled)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateJob {
    pub id: String,
    pub version: String,
    pub phase: UpdatePhase,
    pub message: String,
    pub log_path: PathBuf,
    #[serde(default)]
    pub confirmation: Option<confirmation::Confirmation>,
    /// What held a refused update back. A refused job ends `Failed` with this
    /// set and `message` naming the same reasons, so a reader that predates
    /// this field still shows them rather than a cancellation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal: Option<impact::Refusal>,
    /// The conversations that had work in flight when the update began, and
    /// what became of it. Empty until the update has changed a provider.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub in_flight: Vec<in_flight::Outcome>,
    /// The release whose worker owns this job. Releases up to 0.2.3 do not
    /// record it; their workers checked the successor daemon through their
    /// own wire protocol, so a newer target could fail that check while
    /// serving correctly. A worker that records its release confirms the
    /// successor without the protocol, so its failure is its own verdict.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_by: Option<String>,
}

impl UpdateError {
    /// What a refused update's record keeps. A refusal is not a phase of its
    /// own: windows and CLIs of other versions read the job, and an unknown
    /// phase would hide it from them. They read `Failed` and the message.
    fn refusal(&self) -> Option<impact::Refusal> {
        match self {
            Self::Refused(refusal) => Some((**refusal).clone()),
            _ => None,
        }
    }

    /// Why a window said it isn't ready for the update, when that is what
    /// stopped it.
    fn window_refusal(&self) -> Option<&str> {
        let Self::Io(error) = self else {
            return None;
        };
        error
            .get_ref()?
            .downcast_ref::<crate::instance::WindowRefusal>()
            .map(|refusal| refusal.reason.as_str())
    }

    /// The job's message for this failure. A refusal keeps every reason on
    /// one line there, the form readers of other versions parse.
    fn record_message(&self) -> String {
        match self {
            Self::Refused(refusal) => refusal.message(),
            error => error.to_string(),
        }
    }
}

impl UpdateJob {
    /// Whether this recorded failure still concerns a release newer than the
    /// installed build.
    #[cfg(feature = "ui")]
    pub fn is_failed_newer_release(&self, installed: &str) -> bool {
        self.phase == UpdatePhase::Failed
            && self.refusal.is_none()
            && is_newer(&self.version, installed).unwrap_or(false)
    }

    pub fn active_confirmation(&self) -> Option<&UpdateConfirmation> {
        matches!(
            self.phase,
            UpdatePhase::AwaitingConfirmation | UpdatePhase::WaitingForIdle
        )
        .then_some(self.confirmation.as_ref())
        .flatten()
    }

    /// Why a review the person already answered is asked again.
    #[cfg(feature = "ui")]
    pub fn review_notice(&self) -> Option<&str> {
        (self.phase == UpdatePhase::AwaitingConfirmation && self.message != REVIEW_READY)
            .then_some(self.message.as_str())
    }
}

/// One version directory inside an installation tree, established from a path
/// alone: `<prefix>/versions/<name>/bin/<executable>` under a privately owned
/// root that carries the installer's marker. The name need not be the version:
/// see [`crate::install::Tree`].
///
/// This deliberately says nothing about which version the installation is
/// currently serving. A release update needs the running tree to be the served
/// one ([`Installation`]); noticing that the served tree has *changed*
/// ([`superseding_ui`]) needs exactly the opposite.
pub(crate) struct InstallLayout {
    pub(crate) prefix: PathBuf,
    pub(crate) version_root: PathBuf,
    pub(crate) version: String,
}

impl InstallLayout {
    pub(crate) fn validated_programs(&self) -> Result<&'static [&'static str], UpdateError> {
        installed::validated_programs(&self.version_root)
    }

    /// What `current` says when it selects this version.
    fn link(&self) -> Result<&Path, UpdateError> {
        self.version_root
            .strip_prefix(&self.prefix)
            .map_err(|_| unsupported_install())
    }
}

#[cfg(feature = "host")]
#[doc(hidden)]
pub fn locate_prefix(executable: &Path) -> Result<PathBuf, UpdateError> {
    locate(executable).map(|layout| layout.prefix)
}

pub(crate) fn locate(executable: &Path) -> Result<InstallLayout, UpdateError> {
    use crate::install::{Error, Install};

    let executable = executable.canonicalize()?;
    let (install, tree) = Install::of(&executable).map_err(|error| match error {
        Error::NotInstalled => unsupported_install(),
        error => error.into(),
    })?;
    if !installed::core_programs(tree.root())
        .iter()
        .all(|name| tree.program(name).is_file())
    {
        return Err(unsupported_install());
    }
    Ok(InstallLayout {
        prefix: install.prefix().to_owned(),
        version_root: tree.root().to_owned(),
        version: tree.version().to_owned(),
    })
}

/// The updater state directory for the installation that holds `executable`.
#[cfg(feature = "ui")]
#[doc(hidden)]
pub fn state_dir_for_executable(executable: &Path) -> Option<PathBuf> {
    Some(locate(executable).ok()?.prefix.join(".update"))
}

/// The stable launch bundle can resolve only the currently selected build.
#[cfg(target_os = "macos")]
pub(crate) fn stable_ui_bundle(
    executable: &Path,
    launcher: &Path,
) -> Result<Option<PathBuf>, UpdateError> {
    if executable
        .file_name()
        .is_none_or(|name| name != "cagents-ui")
    {
        return Ok(None);
    }
    let layout = match locate(executable) {
        Ok(layout) => layout,
        Err(UpdateError::UnsupportedInstallation) => return Ok(None),
        Err(error) => return Err(error),
    };
    // A recovery coordinator from another build cannot assume its UI speaks
    // the new startup connection. Keep direct startup for that fallback.
    if !locate(launcher).is_ok_and(|caller| caller.version_root == layout.version_root)
        || served_version_root(&layout)? != layout.version_root
        || crate::install_guard::has_staged_owner_marker(&layout.version_root)
    {
        return Ok(None);
    }
    let bundle = layout.prefix.join("Cagents.app");
    if !fs::symlink_metadata(&bundle).is_ok_and(|metadata| {
        metadata.is_dir()
            && metadata.uid() == crate::daemon::current_uid()
            && metadata.mode() & 0o022 == 0
    }) {
        // Older or incomplete installs can still open the physical UI.
        return Ok(None);
    }
    let entry = bundle.join("Contents/MacOS/Cagents");
    if !fs::symlink_metadata(&entry).is_ok_and(|metadata| {
        metadata.is_file()
            && metadata.uid() == crate::daemon::current_uid()
            && metadata.mode() & 0o022 == 0
            && metadata.mode() & 0o111 != 0
    }) || !entry.canonicalize().is_ok_and(|physical| physical == entry)
    {
        return Ok(None);
    }
    Ok(Some(bundle))
}

struct Installation {
    prefix: PathBuf,
    /// The folder of the version whose programs do the updating.
    root: PathBuf,
    version: String,
}
impl Installation {
    fn detect() -> Result<Self, UpdateError> {
        if !cfg!(any(
            all(
                target_os = "linux",
                target_arch = "x86_64",
                target_env = "gnu"
            ),
            all(target_os = "macos", target_arch = "aarch64")
        )) {
            return Err(invalid(
                "self-update supports only Linux x86_64 GNU and Apple Silicon macOS release installs",
            ));
        }
        if !cfg!(feature = "full") {
            return Err(invalid(
                "this build cannot update itself; update it with its package manager or installer",
            ));
        }
        Self::from_executable(&crate::process::current_executable()?)
    }

    fn from_executable(executable: &Path) -> Result<Self, UpdateError> {
        let layout = locate(executable)?;
        installed_version(&layout.version)?;
        if layout.prefix.join("current").canonicalize()? != layout.version_root {
            return Err(unsupported_install());
        }
        // Source builds copied into an old release tree must not impersonate it.
        if layout.version != crate::version() {
            return Err(invalid(
                "installed directory and running binary versions differ; reinstall manually",
            ));
        }
        Ok(Self {
            prefix: layout.prefix,
            root: layout.version_root,
            version: layout.version,
        })
    }

    fn state_dir(&self) -> Result<PathBuf, UpdateError> {
        state_dir(&self.prefix)
    }

    /// The version `job` installs. A build that was installed already updates
    /// to itself, wherever it is; the installer puts a release in a folder
    /// named after its version.
    fn target(&self, job: &UpdateJob) -> PathBuf {
        if self.version == job.version {
            self.root.clone()
        } else {
            self.prefix.join("versions").join(&job.version)
        }
    }
}

/// The version the folder `root` is named for, if it is one of the
/// installation at `prefix`. It may be damaged or gone; [`locate`] asks one
/// that has to be whole.
fn version_named<'a>(prefix: &Path, root: &'a Path) -> Option<&'a str> {
    let name = root.file_name()?.to_str()?;
    (root.parent()? == prefix.join("versions")).then(|| crate::install::version_in(name))
}

fn state_dir(prefix: &Path) -> Result<PathBuf, UpdateError> {
    let path = prefix.join(".update");
    match fs::DirBuilder::new().mode(0o700).create(&path) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
        Err(error) => return Err(error.into()),
    }
    let meta = fs::symlink_metadata(&path)?;
    if !meta.is_dir() || meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0 {
        return Err(invalid("unsafe updater state directory"));
    }
    Ok(path)
}

/// Holds the update job lease of the installation at `prefix`, so no job can
/// run or start while the caller changes what that installation serves.
/// [`UpdateError::Busy`] means a job is active: its worker keeps the lease for
/// its whole lifetime, including review and confirmation.
pub(crate) fn exclude_update_jobs(
    prefix: &Path,
) -> Result<crate::instance::OwnedLock, UpdateError> {
    let state = state_dir(prefix)?;
    let lock = acquire_lock(&state)?;
    #[cfg(target_os = "linux")]
    if let Some(job) = read_job(&state)?
        && linux_handoff::pending(&state, &job)?
    {
        return Err(UpdateError::Busy);
    }
    Ok(lock)
}

/// Whether an update job runs for the installation that holds `executable`,
/// whichever runtime directory it updates. Its worker keeps the lease while
/// daemons change, and a crash or a reboot releases it. A worker refuses a
/// lock file that is unsafe to observe, so nobody holds that one.
pub(crate) fn job_runs(executable: &Path) -> bool {
    locate(executable).is_ok_and(|layout| {
        crate::instance::private_lock_is_held(&layout.prefix.join(".update/lock")).unwrap_or(false)
    })
}

/// Left by `install.sh` in a version tree whose readiness it could not
/// verify; a later install of that release revalidates the tree.
const RETAINED_CANDIDATE_MARKER: &str = ".cagents-retained-candidate-v1.json";
/// Left by `install.sh` in a tree it extracted for an update worker, including
/// one kept after that worker's installation failed and rolled back.
const PREPARED_CANDIDATE_MARKER: &str = ".cagents-prepared-candidate-v1.json";

/// Whether `install.sh` left the version tree at `root` as a candidate it has
/// not verified, such as one kept after a failed or rolled-back update. It
/// removes these markers once it verifies a publication; a later install of that
/// release revalidates a marked tree. Releases before that removal left the
/// prepared marker on trees they published, which are refused here too.
pub(crate) fn is_unverified_candidate(root: &Path) -> bool {
    [
        RETAINED_CANDIDATE_MARKER,
        PREPARED_CANDIDATE_MARKER,
        installed::LOCAL_STAGE_MARKER,
    ]
    .iter()
    .any(|marker| fs::symlink_metadata(root.join(marker)).is_ok())
}

/// Whether `install.sh` would refuse to install `version` again because this
/// installation already holds it as an ordinary tree, served or not, such as
/// a staged build that was withdrawn. Only candidate trees it marked can be
/// reinstalled, which revalidates them.
fn holds_installed_tree(prefix: &Path, version: &str) -> bool {
    let root = prefix.join("versions").join(version);
    fs::symlink_metadata(&root).is_ok() && !is_unverified_candidate(&root)
}

fn invalid(message: impl Into<String>) -> UpdateError {
    UpdateError::Invalid(message.into())
}
impl From<crate::install::Error> for UpdateError {
    fn from(error: crate::install::Error) -> Self {
        invalid(error.to_string())
    }
}
/// Manual package changes on macOS use the installer from a system terminal.
fn installer_updates(version: Option<&str>) -> String {
    format!(
        "Use the macOS installer from a system terminal to change the local cagents installation. \
         It says how to stop the running daemon first. Run:\n\n{}",
        installer_command(version)
    )
}

/// The terminal command that installs `version`, or the latest release.
pub(crate) fn installer_command(version: Option<&str>) -> String {
    match version {
        Some(version) => format!(
            "curl -fsSL {}/download/v{version}/install-macos.sh | sh -s -- --version {version}",
            feed::PUBLIC_FEED
        ),
        None => format!(
            "curl -fsSL {}/latest/download/install-macos.sh | sh",
            feed::PUBLIC_FEED
        ),
    }
}

/// A newer release can be offered unless its installed tree needs the local
/// update path. Darwin's signed staging path can reuse an identical tree
/// left by an earlier attempt or rollback.
fn offers_release(installation: &Installation, version: &str) -> Result<bool, UpdateError> {
    Ok(is_newer(version, &installation.version)?
        && (cfg!(target_os = "macos") || !holds_installed_tree(&installation.prefix, version)))
}

/// What a check reports about `release`, newer than the installation.
#[cfg(all(feature = "ui", feature = "development"))]
fn offered(release: Release, installer_only: bool) -> UpdateState {
    if installer_only {
        UpdateState::InstallerAvailable {
            command: installer_command(Some(&release.version)),
            release: Box::new(release),
        }
    } else {
        UpdateState::Available {
            release: Box::new(release),
        }
    }
}

fn installer_updates_only(version: Option<&str>) -> Result<(), UpdateError> {
    if cfg!(target_os = "macos") {
        return Err(invalid(installer_updates(version)));
    }
    Ok(())
}

fn unsupported_install() -> UpdateError {
    UpdateError::UnsupportedInstallation
}
fn stable_version(text: &str) -> Result<Version, UpdateError> {
    let version = Version::parse(text).map_err(|_| invalid("invalid release version"))?;
    if !version.pre.is_empty() || !version.build.is_empty() || version.to_string() != text {
        return Err(invalid(
            "only canonical stable release versions are supported",
        ));
    }
    Ok(version)
}

/// Build metadata identifies a local package but has no release precedence.
/// Keep release tags themselves under `stable_version`'s stricter contract.
fn installed_version(text: &str) -> Result<Version, UpdateError> {
    let mut version = Version::parse(text).map_err(|_| invalid("invalid installed version"))?;
    if !version.pre.is_empty() || version.to_string() != text {
        return Err(invalid(
            "only canonical release-based installations are supported",
        ));
    }
    version.build = semver::BuildMetadata::EMPTY;
    Ok(version)
}

/// Blocking, bounded network discovery. Run on an async runtime's blocking pool.
/// No installation or updater files are created by this call. With `nightlies`
/// it also finds a version that is not offered to everybody yet.
pub fn check(
    nightlies: bool,
    cancellation: &CancellationToken,
) -> Result<UpdateState, UpdateError> {
    #[cfg(all(feature = "ui", feature = "development"))]
    if let Some(root) = std::env::var_os("CAGENTS_EVIDENCE_FIXTURE") {
        let root = Path::new(&root);
        if let Some(release) = review_fixture::release(root)? {
            return Ok(offered(release, review_fixture::offers_installer(root)));
        }
        if let Some(version) = review_fixture::current_version(root)? {
            return Ok(UpdateState::Current { version });
        }
    }
    let installation = match Installation::detect() {
        Ok(installation) => installation,
        Err(UpdateError::UnsupportedInstallation) if runs_from_debian_package() => {
            return debian_package_updates(cancellation);
        }
        Err(error) => {
            return Ok(UpdateState::Unsupported {
                reason: unmanaged_reason(error),
            });
        }
    };
    let feed = match feed::Feed::configured() {
        Ok(feed) => feed,
        Err(reason) => return Ok(UpdateState::Unsupported { reason }),
    };
    let newer = |version: &str| offers_release(&installation, version);
    let release = match newest(&feed, nightlies, newer, cancellation) {
        Err(error @ UpdateError::NoPublishedRelease) => {
            return Ok(UpdateState::Unsupported {
                reason: error.to_string(),
            });
        }
        result => result?,
    };
    Ok(match release {
        Some(release) => UpdateState::Available {
            release: Box::new(release),
        },
        None => UpdateState::Current {
            version: installation.version,
        },
    })
}

/// The newest release on `feed` that `newer` says is an update, verified: the
/// one everybody is offered, or with `nightlies` a later nightly.
fn newest(
    feed: &feed::Feed,
    nightlies: bool,
    newer: impl Fn(&str) -> Result<bool, UpdateError>,
    cancellation: &CancellationToken,
) -> Result<Option<Release>, UpdateError> {
    let latest = feed.latest(&newer, cancellation)?;
    if !nightlies {
        return Ok(latest);
    }
    let nightly = match (feed.nightly(cancellation), &latest) {
        (Ok(nightly), _) => nightly,
        // It must not keep anybody from the release that was found.
        (Err(error), Some(_)) if !matches!(error, UpdateError::Cancelled) => {
            tracing::warn!(%error, "could not read the name of the newest nightly");
            None
        }
        (Err(error), _) => return Err(error),
    };
    let Some(nightly) = nightly else {
        return Ok(latest);
    };
    let later = match &latest {
        Some(latest) => stable_version(&nightly)? > stable_version(&latest.version)?,
        None => true,
    };
    if !later || !newer(&nightly)? {
        return Ok(latest);
    }
    match (feed.release(&nightly, cancellation), latest) {
        (Ok(release), _) => Ok(Some(Release {
            nightly: true,
            ..release
        })),
        (Err(error), Some(latest)) if !matches!(error, UpdateError::Cancelled) => {
            tracing::warn!(%error, nightly, "the newest nightly is unusable");
            Ok(Some(latest))
        }
        // Nobody can go to it from here, so there is nothing newer.
        (Err(error @ (UpdateError::Unpublished(_) | UpdateError::OtherVersion)), None) => {
            tracing::warn!(%error, nightly, "the newest nightly is none to go to from here");
            Ok(None)
        }
        (Err(error), _) => Err(error),
    }
}

/// Whether the published `release` is an upgrade from the `installed`
/// version. A local build's metadata gives it no precedence over a release
/// with the same base version.
fn is_newer(release: &str, installed: &str) -> Result<bool, UpdateError> {
    Ok(stable_version(release)? > installed_version(installed)?)
}

/// Where the Debian package keeps its programs, and dpkg's record of the files
/// it installed. Other packagers may choose the same directory.
const DEBIAN_PACKAGE_PROGRAMS: &str = "/usr/libexec/cagents";
const DEBIAN_PACKAGE_RECORD: &str = "/var/lib/dpkg/info/cagents.list";

fn runs_from_debian_package() -> bool {
    Path::new(DEBIAN_PACKAGE_RECORD).is_file()
        && crate::process::current_executable()
            .and_then(|path| path.canonicalize())
            .is_ok_and(|path| path.starts_with(DEBIAN_PACKAGE_PROGRAMS))
}

/// What the published releases mean for the Debian package. No APT repository
/// carries it, so only the person can install the next one.
fn debian_package_updates(cancellation: &CancellationToken) -> Result<UpdateState, UpdateError> {
    let newest = match feed::Feed::configured() {
        Ok(feed) => match feed.latest(
            |version| is_newer(version, crate::build_version::PRODUCT),
            cancellation,
        ) {
            Ok(Some(release)) => DebianRelease::Newer(release.version),
            Ok(None) => DebianRelease::Installed,
            Err(UpdateError::NoPublishedRelease) => DebianRelease::Unknown,
            Err(error) => return Err(error),
        },
        Err(_) => DebianRelease::Unknown,
    };
    Ok(UpdateState::Unsupported {
        reason: newest.about(),
    })
}

/// The newest published release, as the Debian package sees it.
enum DebianRelease {
    Newer(String),
    Installed,
    /// This build cannot read the published releases.
    Unknown,
}

impl DebianRelease {
    fn about(&self) -> String {
        const DOWNLOAD: &str = "cagents.carsonburke.com/download";
        match self {
            Self::Newer(version) => format!(
                "cagents {version} is available. The Debian package doesn't update by itself. \
                 To update, download the new .deb from {DOWNLOAD} and install it with apt."
            ),
            Self::Installed => format!(
                "cagents is up to date. The Debian package doesn't update by itself. When a new \
                 version is out, download its .deb from {DOWNLOAD} and install it with apt."
            ),
            Self::Unknown => format!(
                "The Debian package doesn't update by itself. To update, download the latest \
                 .deb from {DOWNLOAD} and install it with apt."
            ),
        }
    }
}

/// Why this build cannot update itself, in the words its About page shows.
/// Installs another tool manages say which tool, rather than describing the
/// layout this build looked for.
fn unmanaged_reason(error: UpdateError) -> String {
    // Only a layout install.sh did not make belongs to another tool; any
    // other failure of a self-managed install is reported as it is.
    if !matches!(error, UpdateError::UnsupportedInstallation) {
        return error.to_string();
    }
    let executable = crate::process::current_executable().and_then(|path| path.canonicalize());
    match executable {
        Ok(path) if path.components().any(|part| part.as_os_str() == "target") => {
            "This is a build from source. Install a release to receive updates.".into()
        }
        Ok(path)
            if (path.starts_with("/usr") && !path.starts_with("/usr/local"))
                || path.starts_with("/opt") =>
        {
            "Installed by your system's package manager. Update cagents with it.".into()
        }
        _ => "This copy of cagents was not installed by its installer, so it cannot update itself. Update it the way you installed it.".into(),
    }
}

/// Explicit user authorization: this starts a detached worker, not an in-process
/// task. Its inherited lock closes the double-click / concurrent-window race.
#[derive(Serialize, Deserialize)]
enum UpdateRequest {
    Release(Release),
    ReleaseFromTerminal(Release),
    Installed {
        root: PathBuf,
    },
    InstalledFromTerminal {
        root: PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window_owner_bin: Option<PathBuf>,
    },
}

/// Whether this build checks for updates. Development only checks when
/// the native evidence fixture supplies a result.
pub fn discovers_releases() -> bool {
    #[cfg(all(feature = "ui", feature = "development"))]
    if std::env::var_os("CAGENTS_EVIDENCE_FIXTURE")
        .is_some_and(|root| review_fixture::has_check_result(Path::new(&root)))
    {
        return true;
    }
    crate::instance::NAME != "development"
}

pub fn apply(release: &Release) -> Result<UpdateJob, UpdateError> {
    // A native evidence session may be offered the fixture's release, and
    // never installs any release.
    #[cfg(all(feature = "ui", feature = "development"))]
    if std::env::var_os("CAGENTS_EVIDENCE_FIXTURE").is_some() {
        return Err(invalid(
            "a native evidence session never installs a release",
        ));
    }
    recovery::inspect_pending_current()?;
    let installation = Installation::detect()?;
    if stable_version(&release.version)? <= installed_version(&installation.version)? {
        return Err(invalid(
            "selected release is not newer than the running installation",
        ));
    }
    start_job(
        &installation,
        &release.version,
        &UpdateRequest::Release(release.clone()),
    )
}

pub fn apply_installed(executable: &Path) -> Result<UpdateJob, UpdateError> {
    apply_installed_from(Some(executable))
}

fn apply_installed_from(window_candidate: Option<&Path>) -> Result<UpdateJob, UpdateError> {
    installer_updates_only(None)?;
    recovery::inspect_pending_current()?;
    let mut installation = running_installation()?;
    let layout = locate(&crate::process::current_executable()?)?;
    let served = served_version_root(&layout)?;
    let candidate = match window_candidate {
        None => installed_terminal_candidate(&layout, &served)?,
        Some(executable) => {
            if executable.canonicalize()? != served.join("bin/cagents-ui").canonicalize()? {
                return Err(invalid(
                    "the installed candidate changed; inspect the installation again",
                ));
            }
            served.clone()
        }
    };
    // The candidate owns its update. For a privately staged CLI, compare
    // against the public version so an absent daemon still permits the switch.
    let source_layout = if candidate == served {
        layout
    } else {
        locate(&served.join("bin/cagents"))?
    };
    let (version, window_owner_bin) =
        installed_entry_worker(&source_layout, &candidate, window_candidate.is_none())?;
    installation.version = version;
    installation.root.clone_from(&candidate);
    start_job(
        &installation,
        &installation.version,
        &if window_candidate.is_none() {
            UpdateRequest::InstalledFromTerminal {
                root: candidate,
                window_owner_bin,
            }
        } else {
            UpdateRequest::Installed { root: served }
        },
    )
}

fn installed_entry_worker(
    window: &InstallLayout,
    served: &Path,
    terminal: bool,
) -> Result<(String, Option<PathBuf>), UpdateError> {
    installed::validated_programs(served)?;
    let source = source::inspect_installed_identity()?;
    let owner = installed_daemon_owner(window)?;
    // A header cannot choose a coordinator. Keep the original socket peer's
    // pidfd/proof through this exact kernel-owned installation recheck.
    let executable = owner
        .as_ref()
        .map(|owner| owner.version_root.join("bin/cagentsd"));
    source.verify_owner(executable.as_deref())?;
    let window_owner = if terminal && source.proof.is_none() && window.version_root == served {
        // Staging can select the target before replacing the windows. Only an
        // authenticated window of this installation can supply that source.
        let _launch = crate::instance::LaunchFence::recovery()?;
        let windows = crate::instance::verified_running_windows()?;
        let window_owner = crate::install_guard::window_owner_bin(&window.prefix, &windows)?;
        if served_version_root(window)? != served {
            return Err(invalid(
                "the installed candidate changed; inspect the installation again",
            ));
        }
        source.verify_owner(None)?;
        window_owner
            .map(|bin| locate(&bin.join("cagents-ui")))
            .transpose()?
    } else {
        None
    };
    let version = installed_candidate_version(
        window_owner.as_ref().unwrap_or(window),
        &locate(&served.join("bin/cagents"))?,
        owner.as_ref(),
        source.protocol,
        source.proof.as_ref(),
    )?;
    Ok((
        version,
        window_owner.map(|owner| owner.version_root.join("bin")),
    ))
}

/// Return the served candidate's version after source admission and the no-op
/// check. The candidate updater rechecks the source and its installed owner.
fn installed_candidate_version(
    window: &InstallLayout,
    served: &InstallLayout,
    daemon: Option<&InstallLayout>,
    source_protocol: u16,
    source_proof: Option<&crate::model::HostSessionProof>,
) -> Result<String, UpdateError> {
    if !source::is_qualified_source(source_protocol) {
        return Err(source::unsupported_source(source_protocol));
    }
    let replaces_daemon = source_proof.is_some()
        && (source_protocol != crate::terminal_ipc::PROTOCOL_VERSION
            || daemon.is_some_and(|owner| owner.version_root != served.version_root));
    if !replaces_daemon && served.version_root == window.version_root {
        return Err(invalid(if source_proof.is_some() {
            "the installed application is already running"
        } else {
            "This version is already installed, but its background service isn't running. Your chats are kept. Open Cagents to start it, or close Cagents first if it is open."
        }));
    }
    Ok(served.version.clone())
}

fn installed_daemon_owner(layout: &InstallLayout) -> Result<Option<InstallLayout>, UpdateError> {
    let Some(executable) =
        crate::daemon::running_executable().map_err(|error| invalid(error.to_string()))?
    else {
        return Ok(None);
    };
    let owner = locate(&executable)?;
    if owner.prefix != layout.prefix || executable.file_name().is_none_or(|name| name != "cagentsd")
    {
        return Err(invalid(
            "The running background service belongs to another installation; finish its update from that installation.",
        ));
    }
    Ok(Some(owner))
}

/// CLI entry point for the same leased worker, exact preview and window fence
/// used by the application. The served candidate always supplies the worker.
pub fn upgrade_installed(yes: bool, policy: impact::Policy) -> Result<UpdateJob, UpdateError> {
    let _interrupt = cancellation::Interrupt::install()?;
    if cancellation::requested() {
        return Err(UpdateError::Cancelled);
    }
    let initial = apply_installed_from(None)?;
    drive_terminal_review(initial, yes, policy)
}

fn installed_terminal_candidate(
    caller: &InstallLayout,
    served: &Path,
) -> Result<PathBuf, UpdateError> {
    if installed_beside(caller, served)? {
        installed::Selection::capture(caller)?;
        return Ok(caller.version_root.clone());
    }
    Ok(served.to_owned())
}

/// Whether `caller` was installed beside the `served` version for its own
/// command to switch to.
fn installed_beside(caller: &InstallLayout, served: &Path) -> Result<bool, UpdateError> {
    if caller.version_root == served {
        return Ok(false);
    }
    match fs::symlink_metadata(caller.version_root.join(installed::LOCAL_STAGE_MARKER)) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn macos_device_release(version: &str) -> Result<(String, String), UpdateError> {
    let version = installed_version(version)?.to_string();
    let release = feed::Feed::configured()
        .map_err(invalid)?
        .macos_for_protocol(
            &version,
            crate::terminal_ipc::PROTOCOL_VERSION,
            &CancellationToken::for_terminal(),
        )?;
    Ok((version, crate::digest::hex(&release.metadata)))
}

pub fn upgrade_release(
    version: &str,
    yes: bool,
    policy: impact::Policy,
    require_release: Option<(&str, u16)>,
) -> Result<UpdateJob, UpdateError> {
    if require_release.is_some() && !cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        return Err(invalid(
            "A required Apple Silicon release can only be installed on an Apple Silicon Mac",
        ));
    }
    let _interrupt = cancellation::Interrupt::install()?;
    recovery::inspect_pending_current()?;
    let installation = Installation::detect()?;
    let selected = selected_upgrade(
        &installation,
        version,
        require_release.map(|(_, protocol)| protocol),
    )?;
    if let Some((digest, _)) = require_release
        && selected.metadata != feed::parse_digest(digest)?
    {
        return Err(invalid(
            "The signed release changed since it was checked on the controlling computer",
        ));
    }
    if cancellation::requested() {
        return Err(UpdateError::Cancelled);
    }
    let initial = start_job(
        &installation,
        &selected.version,
        &UpdateRequest::ReleaseFromTerminal(selected.clone()),
    )?;
    drive_terminal_review(initial, yes, policy)
}

/// The verified release `version`, when it is newer than `installation`.
fn selected_upgrade(
    installation: &Installation,
    version: &str,
    required_protocol: Option<u16>,
) -> Result<Release, UpdateError> {
    let parsed = stable_version(version)?;
    let feed = feed::Feed::configured().map_err(invalid)?;
    let cancellation = CancellationToken::for_terminal();
    let selected = match required_protocol {
        Some(protocol) => feed.macos_for_protocol(version, protocol, &cancellation)?,
        None => feed.release(version, &cancellation)?,
    };
    if stable_version(&selected.version)? != parsed
        || parsed <= installed_version(&installation.version)?
    {
        return Err(invalid(
            "selected release is not newer than the running installation",
        ));
    }
    Ok(selected)
}

/// Inspect retained preparation before constructing a new update census.
pub fn inspect_pending_recovery(
    candidate_cli: &Path,
    census: Option<&Path>,
) -> Result<(), UpdateError> {
    recovery::inspect_pending(candidate_cli, census)
}

/// Explicit checkpoint-bound continuation through the shared recovery owner.
pub fn recover_pending(
    checkpoint: &str,
    yes: bool,
    census: Option<&Path>,
) -> Result<String, UpdateError> {
    pending_recovery::run(checkpoint, yes, census)
}

/// The reviewed source, authenticated again: a preview never authorizes
/// acting on a different owner.
fn source_client_for(daemon: &impact::DaemonImpact) -> Result<source::Client, UpdateError> {
    let socket = crate::terminal_ipc::daemon_socket_path()?;
    let client = source::Client::connect(&socket).map_err(|error| invalid(error.to_string()))?;
    if *client.proof() != daemon.capability.proof {
        return Err(invalid(
            "The source changed since its update impact was reviewed",
        ));
    }
    Ok(client)
}

fn running_installation() -> Result<Installation, UpdateError> {
    let layout = locate(&crate::process::current_executable()?)?;
    if layout.version != crate::version() {
        return Err(unsupported_install());
    }
    Ok(Installation {
        prefix: layout.prefix,
        root: layout.version_root,
        version: layout.version,
    })
}

fn start_job(
    installation: &Installation,
    version: &str,
    request: &UpdateRequest,
) -> Result<UpdateJob, UpdateError> {
    #[cfg(target_os = "macos")]
    let _publication = crate::install_guard::admit_darwin_update_start().map_err(|error| {
        if error.kind() == io::ErrorKind::WouldBlock {
            UpdateError::Busy
        } else {
            error.into()
        }
    })?;

    recovery::inspect_pending_current()?;
    let state = installation.state_dir()?;
    let lock = exclude_update_jobs(&installation.prefix)?;
    #[cfg(target_os = "macos")]
    ready_plan::begin_new_job()?;
    #[cfg(target_os = "macos")]
    if let Some(previous) = cutover::read_job(&state)? {
        let layout = locate(&installation.prefix.join("current/bin/cagents"))?;
        if cutover::pending_selected(&layout, &state, &previous)? {
            return Err(UpdateError::Busy);
        }
    }
    retention::before_start(&state);
    let id = uuid::Uuid::new_v4().to_string();
    let job = UpdateJob {
        id: id.clone(),
        version: version.into(),
        phase: UpdatePhase::Starting,
        message: "Starting verified update".into(),
        log_path: state.join(format!("{id}.log")),
        confirmation: None,
        refusal: None,
        in_flight: Vec::new(),
        recorded_by: Some(crate::version().into()),
    };
    let log = publish_worker_job(&state, &job, request)?;
    let executable = installation.root.join("bin/cagents");
    // The worker starts daemons and windows, which raise their own limits.
    let mut worker = crate::descriptor_limit::companion(&executable);
    // SAFETY: see `leave_process_tree`.
    unsafe { worker.pre_exec(leave_process_tree) };
    match spawn_update_worker(worker, &id, log, &lock) {
        Ok(mut child) => {
            // spawn confirmed exec; the worker now owns the inherited lease.
            // Close our copy without unlocking its shared description.
            drop(lock.into_file());
            thread::spawn(move || {
                let _ = child.wait();
            });
            Ok(job)
        }
        Err(error) => {
            let mut failed = job;
            failed.phase = UpdatePhase::Failed;
            failed.message = format!("Could not start update helper: {error}");
            write_job(&state, &failed)?;
            Err(error.into())
        }
    }
}

/// The caller holds the worker lease from preparation through spawn.
fn publish_worker_job(
    state: &Path,
    job: &UpdateJob,
    request: &UpdateRequest,
) -> Result<File, UpdateError> {
    let bytes = serde_json::to_vec(request)?;
    let request_path = state.join(format!("{}.request", job.id));
    let mut request_file = private_create(&request_path)?;
    let staged = (|| {
        request_file.write_all(&bytes)?;
        request_file.sync_all()?;
        let log = private_create(&job.log_path)?;
        // Initializing cancellation syncs the directory entries before status
        // can point to the request or retire the previous job's resume data.
        let nonce = confirmation::initialize(state, &job.id)
            .inspect_err(|_| discard_unpublished_artifact(&job.log_path))?;
        Ok::<_, UpdateError>((log, nonce))
    })();
    let (log, nonce) = staged.inspect_err(|_| discard_unpublished_artifact(&request_path))?;
    if let Err(error) = write_new_job(state, job) {
        // A rename can succeed before the status directory fails to sync.
        // Keep the files when status names this job or cannot be read.
        if read_job(state).is_ok_and(|current| current.is_none_or(|current| current.id != job.id)) {
            for path in [&request_path, &job.log_path, &nonce] {
                discard_unpublished_artifact(path);
            }
        }
        return Err(error);
    }
    Ok(log)
}

fn discard_unpublished_artifact(path: &Path) {
    if let Err(error) = fs::remove_file(path) {
        tracing::warn!(%error, path = %path.display(), "could not remove an unpublished update file");
    }
}

/// Goes on as a process that isn't below the one that starts it. The background
/// service takes what runs below it, and what that starts, for a session it
/// hosts, and would refuse the worker's requests.
///
/// For `pre_exec`. The process in between ends at once, so the child that
/// whoever starts this waits for says nothing about the program.
fn leave_process_tree() -> io::Result<()> {
    // SAFETY: async-signal-safe calls with scalar arguments. The process in
    // between leaves without running anything of its parent's.
    unsafe {
        let between = libc::getpid();
        match libc::fork() {
            -1 => return Err(io::Error::last_os_error()),
            0 => {
                while libc::getppid() == between {
                    libc::usleep(1000);
                }
            }
            _ => libc::_exit(0),
        }
    }
    Ok(())
}

fn spawn_update_worker(
    mut command: Command,
    job: &str,
    log: File,
    lock: &crate::instance::OwnedLock,
) -> io::Result<std::process::Child> {
    command
        .arg("update-worker")
        .arg(job)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log));
    let fd = lock.as_raw_fd();
    // SAFETY: only async-signal-safe syscalls run after fork. The duplicate keeps
    // the same flock alive until the worker exits, even if every UI disappears.
    unsafe {
        command.pre_exec(move || {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            if libc::dup2(fd, WORKER_LOCK_FD) == -1 {
                return Err(io::Error::last_os_error());
            }
            if libc::fcntl(WORKER_LOCK_FD, libc::F_SETFD, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command.spawn()
}

/// Returns the latest operation, including retained failure diagnostics.
pub fn status() -> Result<Option<UpdateJob>, UpdateError> {
    let executable = crate::process::current_executable()?;
    if executable
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .and_then(Path::file_name)
        != Some(std::ffi::OsStr::new("versions"))
    {
        return Ok(None);
    }
    let installation = running_installation()?;
    let state = installation.prefix.join(".update");
    if !state.exists() {
        return Ok(None);
    }
    let state = installation.state_dir()?;
    let mut job: UpdateJob = match read_private(&state.join("status.json"), JOB_STATE_LIMIT) {
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(UpdateError::Io(error)) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    #[cfg(target_os = "macos")]
    if job.phase == UpdatePhase::Failed {
        if ready_plan::held_return_in_progress(&state, &job)? {
            job.phase = UpdatePhase::Installing;
            job.message = "Reopening the current version".into();
            job.refusal = None;
            return Ok(Some(job));
        }
        let layout = locate(&installation.prefix.join("current/bin/cagents"))?;
        if cutover::pending_selected(&layout, &state, &job)? {
            if let Some(reason) = cutover::selected_start_failure(&state, &job)? {
                job.message.push('\n');
                job.message.push_str(&reason);
            } else {
                job.phase = UpdatePhase::Installing;
                job.message = "Finishing the update".into();
                job.refusal = None;
            }
            return Ok(Some(job));
        }
    }
    if !job.phase.is_terminal() {
        match acquire_lock(&state) {
            Ok(_lock) => {
                // A worker may have completed (or a later job may have run)
                // between the initial snapshot and acquiring this lease.
                job = serde_json::from_slice(&read_private(
                    &state.join("status.json"),
                    JOB_STATE_LIMIT,
                )?)?;
                if !job.phase.is_terminal() {
                    #[cfg(target_os = "linux")]
                    if linux_handoff::pending(&state, &job)? {
                        return Ok(Some(job));
                    }
                    #[cfg(target_os = "macos")]
                    {
                        let layout = locate(&installation.prefix.join("current/bin/cagents"))?;
                        if cutover::pending_selected(&layout, &state, &job)?
                            || ready_plan::reserves_job(&state, &job)?
                        {
                            return Ok(Some(job));
                        }
                    }
                    job.phase = UpdatePhase::Failed;
                    job.confirmation = None;
                    job.message =
                        "Update helper exited before completion; see the private update log".into();
                    write_job(&state, &job)?;
                }
            }
            Err(UpdateError::Busy) => (),
            Err(error) => return Err(error),
        }
    }
    #[cfg(feature = "ui")]
    resume_census::enrich(&state, &mut job);
    Ok(Some(job))
}

/// The update job as a window should present it.
///
/// A failure recorded by an older worker after this window's own build, its
/// target, took over is settled here: while that worker is still finishing it
/// reads as still updating, and once the target's own verifier has proven the
/// service it reads, and is recorded, as complete. A failure that a later
/// switch of `current` resolved is not shown at all. Anything unproven keeps
/// the failure visible.
#[cfg(feature = "ui")]
pub fn status_for_ui() -> Result<Option<UpdateJob>, UpdateError> {
    #[cfg(feature = "development")]
    if let Some(root) = std::env::var_os("CAGENTS_EVIDENCE_FIXTURE")
        && let Some(job) = review_fixture::read(Path::new(&root))?
    {
        return Ok(Some(job));
    }
    let Some(job) = status()? else {
        return Ok(None);
    };
    Ok(present_for_ui(job, reconcile_failure))
}

/// Remembers that someone put away what the failed `job` said, so that no
/// window brings it up again. Another attempt is another job.
#[cfg(feature = "ui")]
pub fn put_failure_aside(job: &str) -> Result<(), UpdateError> {
    write_state_file(&running_installation()?.state_dir()?, PUT_ASIDE, &job)
}

/// Whether `job` failed and someone has put away what it said.
#[cfg(feature = "ui")]
pub fn is_put_aside(job: &UpdateJob) -> bool {
    job.phase == UpdatePhase::Failed
        && running_installation().is_ok_and(|installation| {
            failure_put_aside(&installation.prefix.join(".update")).as_ref() == Some(&job.id)
        })
}

#[cfg(feature = "ui")]
fn failure_put_aside(state: &Path) -> Option<String> {
    let bytes = read_private(&state.join(PUT_ASIDE), JOB_STATE_LIMIT).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// `job` as a window shows it, settling a failure through `reconcile`.
#[cfg(feature = "ui")]
fn present_for_ui(
    job: UpdateJob,
    reconcile: impl FnOnce(&UpdateJob) -> Result<Reconciled, UpdateError>,
) -> Option<UpdateJob> {
    if job.phase != UpdatePhase::Failed {
        return Some(job);
    }
    // Missing evidence or an incompatible/starting daemon keeps the failure
    // visible. Reconciliation must never conceal an unresolved replacement.
    match reconcile(&job).unwrap_or(Reconciled::Shown) {
        Reconciled::Shown => Some(job),
        Reconciled::Superseded => None,
        Reconciled::Finishing => Some(finishing_presentation(job)),
        // Shown complete only once recorded so. A lease taken since, or a
        // record or receipt changed since, is judged again at the next poll.
        Reconciled::Completed { proof, state } => match settle_as_completed(&state, &job, &proof) {
            Ok(true) => Some(completed_presentation(job)),
            Ok(false) => Some(finishing_presentation(job)),
            Err(error) => {
                tracing::warn!(%error, "could not record the verified update as complete");
                Some(job)
            }
        },
    }
}

#[cfg(feature = "ui")]
enum Reconciled {
    Shown,
    /// A later switch of `current` resolved it; there is nothing to show.
    Superseded,
    /// The worker that recorded it has not finished; ask again.
    Finishing,
    /// The target's verifier proved `proof` serving, and it still serves.
    Completed {
        proof: crate::model::HostSessionProof,
        state: PathBuf,
    },
}

#[cfg(feature = "ui")]
fn reconcile_failure(job: &UpdateJob) -> Result<Reconciled, UpdateError> {
    let window = locate(&crate::process::current_executable()?)?;
    let served = served_version_root(&window)?;
    let daemon = installed_daemon_owner(&window)?;
    if job.version == window.version {
        let state = window.prefix.join(".update");
        // Settle Failed -> Complete structurally ONLY when all three hold:
        // (a) `current` points to `job.version` and the live daemon serves
        //     `job.version` (not rolled back),
        // (b) the job's recovery receipt proves `Outcome::Usable` for that
        //     exact live daemon proof, and
        // (c) `job.refusal.is_none()` (with an older `recorded_by` worker and
        //     no recorded window restore failure).
        if !failed_job_reached_its_target(job, &window, &served, daemon.as_ref())
            || !failure_can_settle_for_target(&state, job)
        {
            return Ok(Reconciled::Shown);
        }
        let proof = match judge_target_failure(
            &target_evidence(&state, &job.id)?,
            std::time::SystemTime::now(),
        ) {
            TargetFailure::Finishing => return Ok(Reconciled::Finishing),
            TargetFailure::Unproven => return Ok(Reconciled::Shown),
            TargetFailure::Reached(proof) => proof,
        };
        // The receipt must describe the daemon serving now, not one that
        // has since restarted.
        let socket = crate::terminal_ipc::local_daemon_socket_path()?;
        source::Peer::confirm_serving(&socket, &served.join("bin/cagentsd"), &proof)?;
        return Ok(if daemon_speaks_version(&window.version)? {
            Reconciled::Completed { proof, state }
        } else {
            Reconciled::Shown
        });
    }
    // Failed local builds cannot be ordered by their metadata. A later switch
    // of `current`, followed by a healthy matched application set, demonstrates
    // supersession; a rollback before the failure was recorded does not.
    let failed = fs::symlink_metadata(window.prefix.join(".update/status.json"))?;
    let current = fs::symlink_metadata(window.prefix.join("current"))?;
    let switched_after_failure = current.file_type().is_symlink()
        && (current.ctime(), current.ctime_nsec()) > (failed.ctime(), failed.ctime_nsec());
    Ok(
        if failed_job_is_superseded(
            job,
            &window,
            &served,
            daemon.as_ref(),
            switched_after_failure,
        ) && daemon_speaks_version(&window.version)?
        {
            Reconciled::Superseded
        } else {
            Reconciled::Shown
        },
    )
}

/// Structural precondition for settling a `Failed` job to `Complete`:
/// - `job.phase == UpdatePhase::Failed`
/// - `job.refusal.is_none()` (intentional refusals/rollbacks never settle)
/// - `job.recorded_by` is absent or from an older version (never overriding a
///   failure recorded by the target build's own worker)
/// - no unrecovered window restore failure was recorded for `job.id`
///
/// Callers additionally verify that `current` points to `job.version`, the
/// live daemon serves `job.version`, and the job's recovery receipt proves
/// `Outcome::Usable` for that exact live daemon proof.
#[cfg(any(feature = "ui", feature = "host", test))]
fn failure_can_settle_for_target(state: &Path, job: &UpdateJob) -> bool {
    job.phase == UpdatePhase::Failed
        && job.refusal.is_none()
        && job.recorded_by.as_deref() != Some(job.version.as_str())
        && !windows::has_restore_failure(state, &job.id)
}

#[cfg(feature = "ui")]
fn daemon_speaks_version(version: &str) -> Result<bool, UpdateError> {
    let socket = crate::terminal_ipc::local_daemon_socket_path()?;
    let mut client = crate::control::ControlClient::connect(&socket)
        .map_err(|error| invalid(error.to_string()))?;
    Ok(client
        .daemon_version()
        .map_err(|error| invalid(error.to_string()))?
        == version)
}

/// Whether the worker that owns the update state is still running.
#[cfg(any(feature = "ui", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Worker {
    Running,
    Finished,
    Unknown,
}

/// What a window can read of a failure recorded against its own build.
#[cfg(any(feature = "ui", test))]
#[derive(Debug)]
struct TargetEvidence {
    /// Read first, so a receipt read after a finished worker is its last.
    worker: Worker,
    receipt: recovery::Reading,
    /// When the failure was recorded.
    recorded: std::time::SystemTime,
}

#[cfg(any(feature = "ui", test))]
#[derive(Debug, PartialEq, Eq)]
enum TargetFailure {
    /// The worker is still verifying the target; its verdict is not in.
    Finishing,
    /// The target's verifier found the service usable, served by this proof.
    Reached(crate::model::HostSessionProof),
    Unproven,
}

/// How long a pending placeholder can stand for a verifier still running: the
/// coordinator stops the verifier at its limit, then saves what it left.
#[cfg(any(feature = "ui", test))]
const PENDING_RECEIPT_PATIENCE: Duration =
    Duration::from_secs(recovery::VERIFIER_LIMIT.as_secs() + 10);

/// How long after recording a failure the worker may still be reopening
/// windows and verifying them before a window stops waiting for it. Past
/// this, the failure is shown as recorded; the target's daemon still settles
/// it once the worker lets go of the lease.
#[cfg(any(feature = "ui", test))]
const FINISHING_WORKER_PATIENCE: Duration = Duration::from_secs(3 * 60);

/// Whether a failed job whose target this window runs is settled, and how.
///
/// An older worker records the failure before it reopens windows, then saves
/// a pending placeholder and runs the target's verifier once more, so a
/// window opened in between can read either the earlier receipt or the
/// placeholder. Only the receipt left by a worker that no longer holds the
/// lease decides; a worker past the bounds above leaves its failure shown.
///
/// A worker killed right after recording the failure, or one whose last
/// verification failed before it saved the placeholder, reads the same as
/// one that finished. If it left the placeholder, nothing proved the service.
/// If it left a usable receipt, its verifier proved this build's daemon and
/// lease owner, which the caller matches to the live daemon, so the update
/// did install and serve; only its window reopening and session reports are
/// missing, and those were never written.
#[cfg(any(feature = "ui", test))]
fn judge_target_failure(evidence: &TargetEvidence, now: std::time::SystemTime) -> TargetFailure {
    // A timestamp in the future means the clock moved; stop waiting.
    let within = |since: std::time::SystemTime, patience: Duration| {
        now.duration_since(since)
            .is_ok_and(|waited| waited < patience)
    };
    match &evidence.receipt {
        recovery::Reading::Pending { since }
            if evidence.worker != Worker::Finished && within(*since, PENDING_RECEIPT_PATIENCE) =>
        {
            TargetFailure::Finishing
        }
        recovery::Reading::Pending { .. } => TargetFailure::Unproven,
        // A worker still holding the lease has not given its last word: no
        // receipt it may yet replace proves anything.
        _ if evidence.worker == Worker::Running => {
            if within(evidence.recorded, FINISHING_WORKER_PATIENCE) {
                TargetFailure::Finishing
            } else {
                TargetFailure::Unproven
            }
        }
        recovery::Reading::Usable(proof) => TargetFailure::Reached(proof.clone()),
        recovery::Reading::Unusable => TargetFailure::Unproven,
    }
}

#[cfg(feature = "ui")]
fn target_evidence(state: &Path, job: &str) -> Result<TargetEvidence, UpdateError> {
    let worker = match crate::instance::private_lock_is_held(&state.join("lock")) {
        Ok(true) => Worker::Running,
        Ok(false) => Worker::Finished,
        Err(_) => Worker::Unknown,
    };
    Ok(TargetEvidence {
        worker,
        receipt: recovery::read_receipt(state, job)?,
        recorded: fs::symlink_metadata(state.join("status.json"))?.modified()?,
    })
}

/// A failure an older worker recorded, while it is still verifying the target.
#[cfg(feature = "ui")]
fn finishing_presentation(mut job: UpdateJob) -> UpdateJob {
    job.phase = UpdatePhase::Installing;
    job.message = "Finishing the update".into();
    job.confirmation = None;
    job.refusal = None;
    job
}

#[cfg(any(feature = "ui", feature = "host"))]
fn completed_presentation(mut job: UpdateJob) -> UpdateJob {
    job.phase = UpdatePhase::Complete;
    job.message = format!(
        "Update installed; cagents {} verified its background service",
        job.version
    );
    job.confirmation = None;
    job.refusal = None;
    job
}

/// Settle a failure that the target's own verifier proved wrong: record the
/// job complete through the ordinary job writer, so the CLI, later windows
/// and later daemons agree, even once the daemon that proved it restarts. The
/// failure as recorded is kept beside it, in `<job>.settled.json`.
///
/// Only with the updater lease held, which no worker then holds, and only
/// while the job and its receipt are still those that were judged: a failure
/// `protocol_check_could_have_failed_it`, for the build serving now, whose
/// receipt shows `proof` serving. Whether `proof` is the daemon serving now
/// is the caller's to establish. Returns whether the job is now complete.
#[cfg(feature = "ui")]
fn settle_as_completed(
    state: &Path,
    judged: &UpdateJob,
    proof: &crate::model::HostSessionProof,
) -> Result<bool, UpdateError> {
    // A worker still holding the lease records its own verdict.
    let _lock = match acquire_lock(state) {
        Err(UpdateError::Busy) => return Ok(false),
        lock => lock?,
    };
    settle_under_worker_lease(state, judged, proof)
}

#[cfg(any(feature = "ui", feature = "host"))]
fn settle_under_worker_lease(
    state: &Path,
    judged: &UpdateJob,
    proof: &crate::model::HostSessionProof,
) -> Result<bool, UpdateError> {
    let current: UpdateJob =
        serde_json::from_slice(&read_private(&state.join("status.json"), JOB_STATE_LIMIT)?)?;
    if current.id != judged.id
        || current.phase != UpdatePhase::Failed
        || current.version != judged.version
        || current.message != judged.message
        || !failure_can_settle_for_target(state, &current)
        || recovery::read_receipt(state, &judged.id)? != recovery::Reading::Usable(proof.clone())
    {
        return Ok(false);
    }
    let history = state.join(format!("{}.settled.json", current.id));
    match private_create(&history) {
        Ok(mut file) => {
            serde_json::to_writer(
                &mut file,
                &serde_json::json!({
                    "settled_by": crate::version(),
                    "settled_at_unix": std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |since| since.as_secs()),
                    "serving": proof,
                    "recorded": current,
                }),
            )?;
            file.sync_all()?;
        }
        // An earlier settle that stopped before the job was rewritten.
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
        Err(error) => return Err(error.into()),
    }
    let completed = completed_presentation(current);
    write_job(state, &completed)?;
    retention::remember_success(state, &completed.id, &completed.phase);
    Ok(true)
}

/// Finish an accepted handoff when the worker exits, or settle an older
/// worker's protocol refusal against the target's own verifier receipt.
#[cfg(feature = "host")]
pub fn settle_as_successor(
    serving: crate::model::HostSessionProof,
    #[cfg(target_os = "macos")] entry_checkpoint: CutoverStartupCheckpoint,
    #[cfg(target_os = "macos")] observe_live: impl FnOnce() -> CutoverLiveInventory + Send + 'static,
) {
    let Ok(executable) = crate::process::current_executable() else {
        return;
    };
    let Ok(layout) = locate(&executable) else {
        // Not an installed build; there is no update record to settle.
        return;
    };
    let state = layout.prefix.join(".update");
    if !state.is_dir() {
        return;
    }
    let spawned =
        thread::Builder::new().name("update-settle".into()).spawn(
            move || match settle_after_worker(
                &layout,
                &state,
                &serving,
                #[cfg(target_os = "macos")]
                entry_checkpoint,
                #[cfg(target_os = "macos")]
                observe_live,
            ) {
                Ok(Some(job)) => {
                    tracing::info!(
                        job,
                        "completed the installed update after the worker exited"
                    );
                }
                Ok(None) => (),
                Err(error) => tracing::warn!(%error, "could not settle the last update's record"),
            },
        );
    if let Err(error) = spawned {
        tracing::warn!(%error, "could not watch the last update's record");
    }
}

#[cfg(feature = "host")]
fn settle_after_worker(
    layout: &InstallLayout,
    state: &Path,
    serving: &crate::model::HostSessionProof,
    #[cfg(target_os = "macos")] entry_checkpoint: CutoverStartupCheckpoint,
    #[cfg(target_os = "macos")] observe_live: impl FnOnce() -> CutoverLiveInventory,
) -> Result<Option<String>, UpdateError> {
    // The kernel wakes this thread when the original worker releases the
    // lease, including on process exit. Keep it through the verdict so a new
    // job cannot change status between reading and recording the outcome.
    let file = open_worker_lock(state)?;
    let _lease = crate::instance::owned_file_lock(file, libc::LOCK_EX)?;
    let Some(job) = read_job(state)? else {
        return Ok(None);
    };
    #[cfg(target_os = "macos")]
    if let Some(completed) = cutover::finish(
        layout,
        state,
        serving,
        job.clone(),
        entry_checkpoint,
        observe_live,
    )? {
        return Ok(Some(completed));
    }
    if job.phase != UpdatePhase::Failed
        || job.version != layout.version
        || !failure_can_settle_for_target(state, &job)
        || served_version_root(layout)? != layout.version_root
    {
        return Ok(None);
    }
    Ok(settle_under_worker_lease(state, &job, serving)?.then_some(job.id))
}

#[cfg(any(feature = "ui", test))]
fn failed_job_is_superseded(
    job: &UpdateJob,
    window: &InstallLayout,
    served: &Path,
    daemon: Option<&InstallLayout>,
    switched_after_failure: bool,
) -> bool {
    job.phase == UpdatePhase::Failed
        && switched_after_failure
        && job.version != window.version
        && window.version_root == served
        && daemon.is_some_and(|owner| {
            owner.prefix == window.prefix && owner.version_root == window.version_root
        })
        && (installed_version(&job.version)
            .ok()
            .zip(installed_version(&window.version).ok())
            .is_some_and(|(target, running)| target <= running)
            // A newer build still installed here but no longer served was
            // withdrawn by selecting this one; its failure no longer applies.
            || fs::read_dir(window.prefix.join("versions")).is_ok_and(|roots| {
                roots.flatten().map(|root| root.path()).any(|root| {
                    version_named(&window.prefix, &root) == Some(job.version.as_str())
                        && root.is_dir()
                        && !is_unverified_candidate(&root)
                })
            }))
}

/// A failed job whose target is the build this window runs, served by its own
/// daemon. Its recovery receipt must still show the service was usable.
#[cfg(any(feature = "ui", test))]
fn failed_job_reached_its_target(
    job: &UpdateJob,
    window: &InstallLayout,
    served: &Path,
    daemon: Option<&InstallLayout>,
) -> bool {
    job.phase == UpdatePhase::Failed
        && job.version == window.version
        && window.version_root == served
        && daemon.is_some_and(|owner| {
            owner.prefix == window.prefix && owner.version_root == window.version_root
        })
}

/// The installed UI executable, when the installation this window runs from has
/// since switched `current` to another version.
///
/// An install performed under a running window - `install.sh`, a package
/// upgrade, or this application's own updater working on behalf of a window
/// that has since been replaced - leaves that window an older executable. When
/// it shares no wire protocol with the daemon either, every terminal it owns
/// fails its handshake, and no amount of retrying can succeed, because the
/// mismatch is between two executables rather than two processes.
///
/// Unlike [`Installation`] this accepts any version string, including the
/// `+local` builds a developer installs, since nothing here is downloaded: the
/// bytes are already installed under a privately owned root.
pub fn superseding_ui() -> Option<PathBuf> {
    let executable = crate::process::current_executable().ok()?;
    if let Some(replacement) = superseding_ui_from(&executable) {
        return Some(replacement);
    }
    let layout = locate(&executable).ok()?;
    if !daemon_protocol_mismatch() {
        return None;
    }
    let owner = installed_daemon_owner(&layout).ok()??;
    (owner.version_root != layout.version_root).then(|| layout.version_root.join("bin/cagents-ui"))
}

/// Whether this process runs from an installation tree: the only place an
/// install can leave it behind, so the only process [`superseding_ui`] can
/// ever find a replacement for. A source build never is one.
pub fn runs_from_installation() -> bool {
    crate::process::current_executable().is_ok_and(|executable| locate(&executable).is_ok())
}

fn daemon_protocol_mismatch() -> bool {
    crate::terminal_ipc::daemon_socket_path()
        .ok()
        .is_some_and(|socket| {
            matches!(
                crate::control::ControlClient::connect(&socket),
                Err(crate::control::ControlError::UnsupportedVersion { .. })
            )
        })
}

fn superseding_ui_from(executable: &Path) -> Option<PathBuf> {
    let layout = locate(executable).ok()?;
    let served = served_version_root(&layout).ok()?;
    if served == layout.version_root || was_left(&layout, &served) {
        return None;
    }
    installed::validated_programs(&served).ok()?;
    // A version for a computer without a screen has none.
    Some(served.join("bin/cagents-ui")).filter(|ui| ui.is_file())
}

/// Whether somebody went back from the version at `root`. `current` still names
/// it until the one before has proven itself again.
fn was_left(layout: &InstallLayout, root: &Path) -> bool {
    crate::install::Install::at(&layout.prefix).is_ok_and(|install| {
        let failed = install.state().failed;
        failed.iter().any(|it| {
            root.file_name()
                .is_some_and(|name| name == it.tree.as_str())
        })
    })
}

/// The version directory this installation currently serves.
///
/// The served tree must belong to this installation and contain the core
/// programs. Callers can still identify the served source during repair.
/// Verify the candidate's full set before selecting a different tree.
fn served_version_root(layout: &InstallLayout) -> Result<PathBuf, UpdateError> {
    let served = layout.prefix.join("current").canonicalize()?;
    let served_layout = locate(&served.join("bin/cagents"))?;
    if served_layout.prefix != layout.prefix || served_layout.version_root != served {
        return Err(invalid(
            "the installation does not serve a complete version of itself",
        ));
    }
    Ok(served)
}

/// Hands the relaunch to a detached helper from the installed version.
///
/// The window cannot orchestrate its own replacement: closing the windows waits
/// for every one of them to exit, and this process is one of them. The helper
/// outlives it, and comes from the installed tree so that the windows it
/// reopens and the daemon they attach to are one matched set.
pub fn restart_into_installed(installed_ui: &Path) -> Result<(), UpdateError> {
    let mut command =
        crate::descriptor_limit::companion(crate::companion::Product::Cli.beside(installed_ui)?);
    command
        .args(["restart-windows", "--instance", crate::instance::NAME])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: `setsid` is async-signal-safe and the only call after fork.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn()?;
    thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// Hidden CLI entrypoint for [`restart_into_installed`].
///
/// Saves and closes every running window, then reopens each one from the served
/// tree. It holds the same launch fence the updater uses, so a release update in
/// flight and this relaunch can never interleave, and a window with unsaved
/// editor work vetoes the close and stays open.
pub fn restart_windows(instance: &str) -> Result<(), UpdateError> {
    // The window that asked and this helper have to agree about which instance
    // they belong to: a development build sitting in a version directory would
    // otherwise have the production helper close windows that are not its own,
    // while its own window stayed open and asked again.
    if instance != crate::instance::NAME {
        return Err(invalid(format!(
            "a {instance} window cannot be reopened by the {} installation",
            crate::instance::NAME
        )));
    }
    let layout = locate(&crate::process::current_executable()?)?;
    if served_version_root(&layout)? != layout.version_root {
        return Err(invalid(
            "only the installed version may reopen saved windows",
        ));
    }
    layout.validated_programs()?;
    let mut guard = crate::instance::UiUpdateGuard::acquire_waiting(UPDATE_GUARD_WAIT)?;
    let windows = guard
        .prepare_and_close_windows_with_preflight(Duration::from_secs(45), |guard| {
            crate::install_guard::preflight_source_panes(guard, None, false).map(|_| ())
        })?;
    // Saving and closing takes as long as the windows need, and another install
    // can land inside it. Reopen whatever is served now, so this relaunch does
    // not hand the reader a window that is already stale again.
    let served = served_version_root(&layout)?;
    guard
        .relaunch_windows(&windows, &served.join("bin/cagents-ui"))
        .map_err(UpdateError::from)
}

#[cfg(test)]
mod tests;

/// A failure an older worker recorded against the build a window runs.
#[cfg(test)]
mod reconciliation_tests;
