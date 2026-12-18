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
mod feed;
mod floor;
mod floor_display;
mod floor_prediction;
mod handoff;
#[cfg(any(feature = "ui", feature = "host"))]
pub mod held_prompt_history;
pub mod in_flight;
mod installed;
#[cfg(target_os = "linux")]
mod linux_handoff;
#[cfg(all(target_os = "linux", feature = "host"))]
#[doc(hidden)]
pub use linux_handoff::accept as accept_linux_update_handoff;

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
pub use recovery::TargetRecoveryRequired;
pub mod source;
pub use confirmation::{
    Choice as UpdateChoice, Confirmation as UpdateConfirmation, cancel, decide,
};
pub mod impact;
mod review;
pub mod source_inspection;
pub use review::render_review;
mod signature;
mod windows;
pub use windows::reopen as reopen_update_windows;
#[cfg(feature = "ui")]
#[doc(hidden)]
pub use windows::{
    PROBE_ARGUMENT as UI_FIRST_FRAME_PROBE, PROBE_RECEIPT as UI_FIRST_FRAME_RECEIPT,
};
#[cfg(feature = "ui")]
pub mod startup;
#[cfg(feature = "ui")]
#[doc(hidden)]
pub use startup::validate_probe_environment;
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

use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

const REPOSITORY: &str = "CarsonBurke/cagents";
const METADATA_LIMIT: u64 = 4 * 1024 * 1024;
const SMALL_ASSET_LIMIT: u64 = 1024 * 1024;
const JOB_STATE_LIMIT: u64 = crate::terminal_ipc::MAX_FRAME_BYTES as u64;
const ARCHIVE_LIMIT: u64 = 4 * 1024 * 1024 * 1024;
const WORKER_LOCK_FD: i32 = 198;
const UPDATE_GUARD_WAIT: Duration = Duration::from_secs(5);
const NO_DAEMON_INSTALLED: &str = "The application files are installed. No daemon was serving before the update, and none is running now; the daemon will start at graphical login.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Handoff {
    Served,
    NoDaemon,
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

#[derive(Clone, Debug, Serialize, Deserialize)]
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
}

/// One version directory inside an installation tree, established from a path
/// alone: `<prefix>/versions/<version>/bin/<executable>` under a privately
/// owned root that carries the installer's marker.
///
/// This deliberately says nothing about which version the installation is
/// currently serving. A release update needs the running tree to be the served
/// one ([`Installation`]); noticing that the served tree has *changed*
/// ([`superseding_ui`]) needs exactly the opposite.
pub(crate) struct InstallLayout {
    pub(crate) prefix: PathBuf,
    pub(crate) version_root: PathBuf,
    version: String,
}

impl InstallLayout {
    pub(crate) fn validated_programs(&self) -> Result<&'static [&'static str], UpdateError> {
        installed::validated_programs(&self.version_root)
    }
}

pub(crate) fn locate(executable: &Path) -> Result<InstallLayout, UpdateError> {
    let executable = executable.canonicalize()?;
    let bin = executable.parent().ok_or_else(unsupported_install)?;
    if bin.file_name().is_none_or(|name| name != "bin") {
        return Err(unsupported_install());
    }
    let version_root = bin.parent().ok_or_else(unsupported_install)?;
    let version = version_root
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(unsupported_install)?;
    let versions = version_root.parent().ok_or_else(unsupported_install)?;
    if versions.file_name().is_none_or(|name| name != "versions") {
        return Err(unsupported_install());
    }
    let prefix = versions.parent().ok_or_else(unsupported_install)?;
    let marker = prefix.join(".cagents-install-root");
    let meta = fs::symlink_metadata(&marker).map_err(|_| unsupported_install())?;
    if !meta.is_file()
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.len() > 64
        || fs::read_to_string(marker)?.trim_end_matches('\n') != "cagents install root"
        || !installed::CORE_PROGRAMS
            .iter()
            .all(|name| bin.join(name).is_file())
    {
        return Err(unsupported_install());
    }
    let prefix_meta = fs::metadata(prefix)?;
    if prefix_meta.uid() != unsafe { libc::geteuid() } || prefix_meta.mode() & 0o022 != 0 {
        return Err(invalid("installation root is not privately owned"));
    }
    Ok(InstallLayout {
        prefix: prefix.to_owned(),
        version_root: version_root.to_owned(),
        version: version.to_owned(),
    })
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
                "browserless builds must be updated with their package manager or installer",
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
            version: layout.version,
        })
    }

    fn state_dir(&self) -> Result<PathBuf, UpdateError> {
        state_dir(&self.prefix)
    }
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
/// No installation or updater files are created by this call.
pub fn check(cancellation: &CancellationToken) -> Result<UpdateState, UpdateError> {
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
    let release = match feed.latest(
        |version| offers_release(&installation, version),
        cancellation,
    ) {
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

/// Whether the published `release` is an upgrade from the `installed`
/// version. A local build's metadata gives it no precedence over a release
/// with the same base version.
fn is_newer(release: &str, installed: &str) -> Result<bool, UpdateError> {
    Ok(stable_version(release)? > installed_version(installed)?)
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
        locate(&served.join("bin/cagents-ui"))?
    };
    let (version, window_owner_bin) =
        installed_entry_worker(&source_layout, &candidate, window_candidate.is_none())?;
    installation.version = version;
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
        served,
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
    served: &Path,
    daemon: Option<&InstallLayout>,
    source_protocol: u16,
    source_proof: Option<&crate::model::HostSessionProof>,
) -> Result<String, UpdateError> {
    if !source::is_qualified_source(source_protocol) {
        return Err(source::unsupported_source(source_protocol));
    }
    let replaces_daemon = source_proof.is_some()
        && (source_protocol != crate::terminal_ipc::PROTOCOL_VERSION
            || daemon.is_some_and(|owner| owner.version_root != served));
    if !replaces_daemon && served == window.version_root {
        return Err(invalid("the installed application is already running"));
    }
    served
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_owned)
        .ok_or_else(unsupported_install)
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
            "The running terminal service belongs to another installation; finish its update from that installation.",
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
    if caller.version_root != served {
        match fs::symlink_metadata(caller.version_root.join(installed::LOCAL_STAGE_MARKER)) {
            Ok(_) => {
                installed::Selection::capture(caller)?;
                return Ok(caller.version_root.clone());
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
    }
    Ok(served.to_owned())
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
    let digest = release
        .metadata
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Ok((version, digest))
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

fn drive_terminal_review(
    initial: UpdateJob,
    yes: bool,
    policy: impact::Policy,
) -> Result<UpdateJob, UpdateError> {
    let mut terminal = NativeTerminalReview {
        progress: progress::TerminalChanges::watch().ok(),
    };
    drive_terminal_review_with(initial, yes, policy, &mut terminal)
}

trait TerminalReview: Write {
    fn status(&mut self) -> Result<Option<UpdateJob>, UpdateError>;
    fn decide(&mut self, job: &str, nonce: &str, choice: UpdateChoice) -> Result<(), UpdateError>;
    fn cancel(&mut self, job: &str) -> Result<bool, UpdateError>;
    fn read_line(&mut self, answer: &mut String) -> io::Result<usize>;
    fn read_review_line(
        &mut self,
        answer: &mut String,
        _review: &UpdateJob,
        _deadline: Instant,
    ) -> io::Result<usize> {
        self.read_line(answer)
    }
    fn is_terminal(&self) -> bool;
    fn interrupted(&self) -> bool;
    fn worker_running(&mut self) -> Result<bool, UpdateError> {
        Ok(false)
    }
    #[cfg(target_os = "macos")]
    fn resume_interrupted_installation(&mut self, _job: &UpdateJob) -> Result<(), UpdateError> {
        Ok(())
    }
    fn pause(&mut self, _deadline: Instant) {
        thread::sleep(Duration::from_millis(250));
    }
}

struct NativeTerminalReview {
    progress: Option<progress::TerminalChanges>,
}

#[derive(Debug, Error)]
#[error("The update review moved on")]
struct PromptChanged;

fn prompt_changed(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|reason| reason.is::<PromptChanged>())
}

fn same_terminal_prompt(shown: &UpdateJob, current: &UpdateJob) -> bool {
    shown.id == current.id
        && shown.phase == current.phase
        && shown.active_confirmation().is_some_and(|shown| {
            current.active_confirmation().is_some_and(|current| {
                shown.nonce == current.nonce && confirmation::now_ms() < current.expires_at_unix_ms
            })
        })
}
impl Write for NativeTerminalReview {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        io::stderr().lock().write(bytes)
    }
    fn flush(&mut self) -> io::Result<()> {
        io::stderr().lock().flush()
    }
}
impl TerminalReview for NativeTerminalReview {
    fn status(&mut self) -> Result<Option<UpdateJob>, UpdateError> {
        status()
    }
    fn decide(&mut self, job: &str, nonce: &str, choice: UpdateChoice) -> Result<(), UpdateError> {
        confirmation::answer_prompt(job, nonce, choice)
    }
    fn cancel(&mut self, job: &str) -> Result<bool, UpdateError> {
        confirmation::cancel(job)
    }
    fn read_line(&mut self, answer: &mut String) -> io::Result<usize> {
        cancellation::read_line(answer)
    }
    fn read_review_line(
        &mut self,
        answer: &mut String,
        shown: &UpdateJob,
        deadline: Instant,
    ) -> io::Result<usize> {
        use progress::TerminalWake;
        let expires = shown.active_confirmation().map(|confirmation| {
            Duration::from_millis(
                confirmation
                    .expires_at_unix_ms
                    .saturating_sub(confirmation::now_ms()),
            )
        });
        let deadline = expires
            .and_then(|expires| Instant::now().checked_add(expires))
            .map_or(deadline, |expires| deadline.min(expires));
        cancellation::read_line_with(answer, |input| {
            let changed = || io::Error::other(PromptChanged);
            let current = || -> io::Result<bool> {
                Ok(Instant::now() < deadline
                    && status()
                        .map_err(io::Error::other)?
                        .as_ref()
                        .is_some_and(|current| same_terminal_prompt(shown, current)))
            };
            let wake_at = self.progress.as_ref().map_or_else(
                || deadline.min(Instant::now() + Duration::from_millis(250)),
                |_| deadline,
            );
            let ready = match progress::TerminalChanges::wait_with_input(
                self.progress.as_ref(),
                Some(input),
                Some(wake_at),
            ) {
                TerminalWake::Input => true,
                TerminalWake::Unavailable => {
                    self.progress = None;
                    false
                }
                TerminalWake::Changed | TerminalWake::Deadline => false,
            };
            if cancellation::requested() {
                return Err(changed());
            }
            if !current()? {
                cancellation::discard_terminal_input(input)?;
                return Err(changed());
            }
            Ok(ready)
        })
    }
    fn is_terminal(&self) -> bool {
        use std::io::IsTerminal;
        io::stdin().is_terminal()
    }
    fn interrupted(&self) -> bool {
        cancellation::requested()
    }
    fn worker_running(&mut self) -> Result<bool, UpdateError> {
        let state = running_installation()?.state_dir()?;
        match acquire_lock(&state) {
            Ok(_lease) => Ok(false),
            Err(UpdateError::Busy) => {
                // Its release is the next change worth waking for.
                if let Some(progress) = &self.progress {
                    progress.follow_lease();
                }
                Ok(true)
            }
            Err(error) => Err(error),
        }
    }
    #[cfg(target_os = "macos")]
    fn resume_interrupted_installation(&mut self, job: &UpdateJob) -> Result<(), UpdateError> {
        if !crate::install_guard::allows_darwin_update_resume()
            || crate::daemon::lease_handoff::has_inherited_lease()?
        {
            return Ok(());
        }
        let state = running_installation()?.state_dir()?;
        let mut report = |message: &str| {
            let _ = writeln!(io::stderr().lock(), "{message}");
        };
        let launch = crate::install_guard::ReadyLaunch::Terminal(&mut report);
        let result = ready_plan::resume_verified_preselection(&state, job, launch);
        if result.is_err()
            && status()?.is_some_and(|current| current.id == job.id && current.phase.is_terminal())
        {
            return Ok(());
        }
        result
    }
    fn pause(&mut self, deadline: Instant) {
        if let Some(progress) = &self.progress {
            if progress.wait(deadline) == progress::TerminalWake::Unavailable {
                self.progress = None;
            }
        } else {
            thread::sleep(Duration::from_millis(250));
        }
    }
}

/// What a terminal says as a confirmed update drains: the turns it waits
/// for when it starts, then each one as it finishes and what remains, so a
/// long wait shows it is still moving and on what.
fn idle_wait_progress(
    previous: Option<&Vec<impact::Waiting>>,
    current: &[impact::Waiting],
) -> Option<String> {
    let names = |items: &[&impact::Waiting]| {
        items
            .iter()
            .map(|item| item.name.as_str())
            .collect::<Vec<_>>()
            .join("\n  ")
    };
    let Some(previous) = previous.filter(|previous| !previous.is_empty()) else {
        if current.is_empty() {
            return None;
        }
        let (terminals, turns): (Vec<_>, Vec<_>) = current.iter().partition(|item| item.terminal);
        let mut started = String::new();
        if !turns.is_empty() {
            started.push_str(&format!(
                "The update installs once these conversations finish their current turn:\n  {}\nNew messages to them wait and are sent after the update.",
                names(&turns)
            ));
        }
        if !terminals.is_empty() {
            if !turns.is_empty() {
                started.push('\n');
            }
            let (lead, what) = match (turns.is_empty(), terminals.len()) {
                (true, 1) => (
                    "The update installs once",
                    "input sent to this terminal reaches its program",
                ),
                (true, _) => (
                    "The update installs once",
                    "input sent to these terminals reaches their programs",
                ),
                (false, 1) => (
                    "It also waits until",
                    "input sent to this terminal reaches its program",
                ),
                (false, _) => (
                    "It also waits until",
                    "input sent to these terminals reaches their programs",
                ),
            };
            started.push_str(&format!("{lead} {what}:\n  {}\n", names(&terminals)));
        }
        // A wait for terminals alone may follow interruptions already made.
        started.push_str(match (turns.is_empty(), terminals.is_empty()) {
            (true, _) => "Ctrl-C cancels the update.\n",
            (false, true) => " Ctrl-C cancels the update; nothing has been interrupted.\n",
            (false, false) => "Ctrl-C cancels the update; nothing has been interrupted.\n",
        });
        return Some(started);
    };
    let held = |items: &[impact::Waiting], item: &impact::Waiting| {
        items
            .iter()
            .any(|other| other.id == item.id && other.terminal == item.terminal)
    };
    let mut progress = String::new();
    for item in previous {
        if !held(current, item) {
            let ended = if item.terminal {
                "'s program has read its input"
            } else {
                " finished"
            };
            progress.push_str(&format!("{}{ended}.\n", item.name));
        }
    }
    let joined: Vec<_> = current
        .iter()
        .filter(|item| !held(previous, item))
        .collect();
    if !joined.is_empty() {
        progress.push_str(&format!("Also waiting for:\n  {}\n", names(&joined)));
    }
    if progress.is_empty() {
        return None;
    }
    if let Some(finishing) = impact::finishing_summary(current) {
        progress.push_str(&format!("{finishing}.\n"));
    }
    Some(progress)
}

fn drive_terminal_review_with(
    initial: UpdateJob,
    yes: bool,
    policy: impact::Policy,
    terminal: &mut impl TerminalReview,
) -> Result<UpdateJob, UpdateError> {
    // The policy asked for, until the first review shows which it uses.
    let mut choose_policy = Some(policy);
    let mut submitted = std::collections::BTreeSet::new();
    let mut waiting = None;
    let mut reviewed = None;
    // The review the person confirmed. A renewal it still covers, by the same
    // rule the worker uses to keep an approval, needs no second answer.
    let mut confirmed: Option<impact::Preview> = None;
    // The worker gives a confirmed wait for turns up to its own limit, and
    // then needs time to install; follow it that long from when it has the
    // release. The download has its own deadline, which grows with the
    // release, so it is followed for as long as it takes.
    let follow = Duration::from_secs(45 * 60) + confirmation::DRAIN_LIMIT;
    let mut deadline = Instant::now() + follow;
    let mut finishing_message_shown = false;
    #[cfg(target_os = "macos")]
    let mut tried_interrupted_installation = false;
    loop {
        if Instant::now() >= deadline {
            return Err(invalid(
                "The update is still running; inspect its progress in the app.",
            ));
        }
        let job = terminal
            .status()?
            .filter(|job| job.id == initial.id)
            .ok_or_else(|| {
                invalid("The update job changed; inspect the current update in the app.")
            })?;
        if matches!(job.phase, UpdatePhase::Starting | UpdatePhase::Downloading) {
            deadline = Instant::now() + follow;
        }
        if job.phase.is_terminal() {
            if terminal.worker_running()? {
                terminal.pause(deadline);
                continue;
            }
            // Refresh after proving the worker has settled: the snapshot read
            // before that lease probe may precede its final recovery report.
            let job = terminal
                .status()?
                .filter(|current| current.id == initial.id)
                .ok_or_else(|| {
                    invalid("The update job changed; inspect the current update in the app.")
                })?;
            return if job.phase == UpdatePhase::Complete {
                Ok(job)
            } else {
                Err(invalid(job.message))
            };
        }
        #[cfg(target_os = "macos")]
        if job.phase == UpdatePhase::Installing
            && !tried_interrupted_installation
            && !terminal.worker_running()?
        {
            terminal.resume_interrupted_installation(&job)?;
            tried_interrupted_installation = true;
            continue;
        }
        if terminal.interrupted() {
            if terminal.cancel(&job.id)? {
                return Err(UpdateError::Cancelled);
            }
            if !finishing_message_shown {
                writeln!(
                    terminal,
                    "The update is already being applied; finishing it before returning."
                )?;
                finishing_message_shown = true;
            }
        } else if let Some(confirmation) = job.active_confirmation() {
            if job.phase == UpdatePhase::WaitingForIdle {
                choose_policy = None;
                let labels = confirmation.preview.waiting_for_idle();
                if let Some(progress) = idle_wait_progress(waiting.as_ref(), &labels) {
                    write!(terminal, "{progress}")?;
                }
                waiting = Some(labels);
                // Approval belongs to this review, even if a worker republishes
                // it with a fresh nonce during its cancellable idle wait.
                submitted.insert(confirmation.nonce.clone());
            }
            if let Some(policy) = choose_policy
                && confirmation.stop.is_none()
                && let Some(daemon) = &confirmation.preview.daemon
            {
                choose_policy = None;
                if daemon.policy != policy {
                    submit_current_choice(
                        terminal,
                        &job.id,
                        &confirmation.nonce,
                        UpdateChoice::Policy(policy),
                    )?;
                    submitted.insert(confirmation.nonce.clone());
                    continue;
                }
            }
            if !submitted.contains(&confirmation.nonce)
                && confirmation::now_ms() < confirmation.expires_at_unix_ms
            {
                if let Some(list) = &confirmation.stop {
                    write!(
                        terminal,
                        "{}",
                        if terminal.is_terminal() {
                            list.render()
                        } else {
                            list.render_preview()
                        }
                    )?;
                    if !terminal.is_terminal() {
                        writeln!(
                            terminal,
                            "Stopping live work needs a terminal. Rerun this command in a terminal."
                        )?;
                    }
                    let is_terminal = terminal.is_terminal();
                    let choice = match floor_display::read_stop_choice_from(
                        |answer| terminal.read_review_line(answer, &job, deadline),
                        is_terminal,
                        list,
                    ) {
                        Ok(choice) => choice,
                        Err(error) => {
                            if terminal.interrupted() {
                                if terminal.cancel(&job.id)? {
                                    return Err(UpdateError::Cancelled);
                                }
                                continue;
                            }
                            if prompt_changed(&error) {
                                continue;
                            }
                            return Err(error.into());
                        }
                    };
                    let accepted = submit_current_choice(
                        terminal,
                        &job.id,
                        &confirmation.nonce,
                        choice.clone(),
                    )?;
                    submitted.insert(confirmation.nonce.clone());
                    if !accepted {
                        // Live work changed while the person was reading or
                        // typing. Reload and display its new list in this CLI.
                        continue;
                    }
                    if matches!(choice, UpdateChoice::Cancel) {
                        return Err(confirmation::closed(&confirmation.preview));
                    }
                    continue;
                }
                if confirmed
                    .as_ref()
                    .is_some_and(|approved| approved.covers(&confirmation.preview))
                {
                    submit_current_choice(
                        terminal,
                        &job.id,
                        &confirmation.nonce,
                        UpdateChoice::Confirm,
                    )?;
                    submitted.insert(confirmation.nonce.clone());
                    continue;
                }
                write!(
                    terminal,
                    "{}",
                    match &reviewed {
                        Some(previous) =>
                            review::render_review_changes(previous, &confirmation.preview),
                        None => render_review(&confirmation.preview),
                    }
                )?;
                let choice = if ordinary_approval(yes, terminal.is_terminal())
                    == Some(OrdinaryChoice::Cancel)
                {
                    let stopped_preview = floor::preview_stop_list(&confirmation.preview);
                    if let Err(error) = &stopped_preview {
                        writeln!(terminal, "Stop preview unavailable: {error}")?;
                    }
                    if let Some(list) = stopped_preview.ok().flatten() {
                        write!(terminal, "{}", list.render_preview())?;
                    }
                    writeln!(
                        terminal,
                        "Rerun this command in a terminal, or with --yes for the ordinary review. Stopping live work always needs a terminal."
                    )?;
                    OrdinaryChoice::Cancel
                } else if let Some(choice) = ordinary_approval(yes, terminal.is_terminal()) {
                    choice
                } else {
                    match prompt_review(terminal, &job, deadline) {
                        Ok(choice) => choice,
                        Err(error) => {
                            if terminal.interrupted() {
                                if terminal.cancel(&job.id)? {
                                    return Err(UpdateError::Cancelled);
                                }
                                continue;
                            }
                            if prompt_changed(&error) {
                                continue;
                            }
                            return Err(error.into());
                        }
                    }
                };
                match choice {
                    OrdinaryChoice::Cancel => {
                        if submit_current_choice(
                            terminal,
                            &job.id,
                            &confirmation.nonce,
                            choice.into(),
                        )? {
                            return Err(confirmation::closed(&confirmation.preview));
                        }
                        submitted.insert(confirmation.nonce.clone());
                    }
                    OrdinaryChoice::InterruptNow => {
                        confirmed = None;
                        reviewed = Some(confirmation.preview.clone());
                        let accepted = submit_current_choice(
                            terminal,
                            &job.id,
                            &confirmation.nonce,
                            choice.into(),
                        )?;
                        if accepted {
                            reviewed = Some(review::interruption_review(&confirmation.preview));
                        }
                        submitted.insert(confirmation.nonce.clone());
                    }
                    OrdinaryChoice::Confirm => {
                        reviewed = Some(confirmation.preview.clone());
                        confirmed = Some(confirmation.preview.clone());
                        submit_current_choice(
                            terminal,
                            &job.id,
                            &confirmation.nonce,
                            choice.into(),
                        )?;
                        submitted.insert(confirmation.nonce.clone());
                    }
                }
            }
        }
        terminal.pause(deadline);
    }
}

/// A concurrent or stale answer leaves the worker's published decision in charge.
fn submit_current_choice(
    terminal: &mut impl TerminalReview,
    job: &str,
    nonce: &str,
    choice: UpdateChoice,
) -> Result<bool, UpdateError> {
    match terminal.decide(job, nonce, choice) {
        Ok(()) => Ok(true),
        Err(UpdateError::DecisionExpired | UpdateError::DecisionAlreadySubmitted) => Ok(false),
        Err(error) => {
            if terminal
                .status()?
                .filter(|current| current.id == job)
                .is_some_and(|current| {
                    current.phase != UpdatePhase::AwaitingConfirmation
                        || current
                            .active_confirmation()
                            .is_none_or(|confirmation| confirmation.nonce != nonce)
                })
            {
                return Ok(false);
            }
            Err(error)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OrdinaryChoice {
    Confirm,
    InterruptNow,
    Cancel,
}
impl From<OrdinaryChoice> for UpdateChoice {
    fn from(choice: OrdinaryChoice) -> Self {
        match choice {
            OrdinaryChoice::Confirm => Self::Confirm,
            OrdinaryChoice::InterruptNow => Self::InterruptNow,
            OrdinaryChoice::Cancel => Self::Cancel,
        }
    }
}

fn ordinary_approval(yes: bool, terminal: bool) -> Option<OrdinaryChoice> {
    if yes {
        Some(OrdinaryChoice::Confirm)
    } else if !terminal {
        Some(OrdinaryChoice::Cancel)
    } else {
        None
    }
}

fn review_answer(answer: &str, working: bool) -> Option<OrdinaryChoice> {
    match answer.trim().to_ascii_lowercase().as_str() {
        "" | "y" | "yes" => Some(OrdinaryChoice::Confirm),
        "i" if working => Some(OrdinaryChoice::InterruptNow),
        "n" | "no" => Some(OrdinaryChoice::Cancel),
        _ => None,
    }
}

fn prompt_review(
    terminal: &mut impl TerminalReview,
    job: &UpdateJob,
    deadline: Instant,
) -> io::Result<OrdinaryChoice> {
    let preview = &job
        .active_confirmation()
        .ok_or_else(|| io::Error::other(PromptChanged))?
        .preview;
    // Interrupting finishes a turn sooner, but no terminal's input.
    let working = preview.daemon.as_ref().is_some_and(|daemon| {
        daemon.policy == impact::Policy::WhenIdle
            && daemon.sessions.iter().any(|session| {
                session.disposition == impact::Disposition::WaitsForIdle
                    && session.wait_reason() != Some(impact::WaitReason::TerminalInput)
            })
    });
    let stops = preview
        .daemon
        .as_ref()
        .is_some_and(impact::DaemonImpact::blocked);
    let input = preview
        .daemon
        .as_ref()
        .is_some_and(impact::DaemonImpact::settling_terminal_input);
    read_review_choice_from(
        |prompt, answer| {
            terminal.write_all(prompt.as_bytes())?;
            terminal.flush()?;
            terminal.read_review_line(answer, job, deadline)
        },
        working,
        stops,
        input,
    )
}

#[cfg(test)]
fn read_review_choice(
    input: &mut impl io::BufRead,
    output: &mut impl Write,
    working: bool,
    stops: bool,
) -> io::Result<OrdinaryChoice> {
    read_review_choice_from(
        |prompt, answer| {
            output.write_all(prompt.as_bytes())?;
            output.flush()?;
            input.read_line(answer)
        },
        working,
        stops,
        false,
    )
}

fn read_review_choice_from(
    mut read_line: impl FnMut(&str, &mut String) -> io::Result<usize>,
    working: bool,
    stops: bool,
    input: bool,
) -> io::Result<OrdinaryChoice> {
    loop {
        let prompt = if working && stops {
            "Enter: review stops when they finish   i: review stops now   n: cancel\n"
        } else if working {
            "Enter: update when they finish   i: interrupt them now   n: cancel\n"
        } else if stops {
            "Enter: review what stops   n: cancel\n"
        } else if input {
            "Update after input arrives? [Y/n] "
        } else {
            "Update now? [Y/n] "
        };
        let mut answer = String::new();
        if read_line(prompt, &mut answer)? == 0 {
            return Ok(OrdinaryChoice::Cancel);
        }
        if let Some(choice) = review_answer(&answer, working) {
            return Ok(choice);
        }
    }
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
    let executable = installation
        .prefix
        .join("versions")
        .join(&installation.version)
        .join("bin/cagents");
    match spawn_update_worker(&executable, &id, log, &lock) {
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

fn spawn_update_worker(
    executable: &Path,
    job: &str,
    log: File,
    lock: &crate::instance::OwnedLock,
) -> io::Result<std::process::Child> {
    let mut command = Command::new(executable);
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
        "Update installed; cagents {} verified its terminal service",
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
            || matches!(
                Path::new(&job.version).components().collect::<Vec<_>>()[..],
                [std::path::Component::Normal(_)]
            ) && {
                let root = window.prefix.join("versions").join(&job.version);
                root.is_dir() && !is_unverified_candidate(&root)
            })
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
/// that has since been replaced - leaves that window speaking the previous
/// wire protocol to a daemon that already speaks the new one. Every terminal it
/// owns then fails its handshake, and no amount of retrying can succeed,
/// because the mismatch is between two executables rather than two processes.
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
    if served == layout.version_root {
        return None;
    }
    installed::validated_programs(&served).ok()?;
    Some(served.join("bin/cagents-ui"))
}

/// The version directory this installation currently serves.
///
/// The served tree must belong to this installation and contain the core
/// programs. Callers can still identify the served source during repair.
/// Verify the candidate's full set before selecting a different tree.
fn served_version_root(layout: &InstallLayout) -> Result<PathBuf, UpdateError> {
    let served = layout.prefix.join("current").canonicalize()?;
    let served_layout = locate(&served.join("bin/cagents-ui"))?;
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
    let mut command = Command::new(crate::companion::Product::Cli.beside(installed_ui)?);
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

/// Hidden CLI entrypoint. Only a worker spawned by `apply` has the inherited
/// lease. Re-fetches the selected release from the fixed repository before use.
pub fn run_worker(job_id: &str) -> Result<(), UpdateError> {
    if uuid::Uuid::parse_str(job_id)
        .ok()
        .is_none_or(|id| id.to_string() != job_id)
    {
        return Err(invalid("invalid update job identifier"));
    }
    let installation = running_installation()?;
    let state = installation.state_dir()?;
    let _lock = inherited_lock(&state)?;
    let mut job: UpdateJob =
        serde_json::from_slice(&read_private(&state.join("status.json"), JOB_STATE_LIMIT)?)?;
    #[cfg(target_os = "macos")]
    if job.id == job_id && matches!(job.phase, UpdatePhase::Installing | UpdatePhase::Failed) {
        let recovered = ready_plan::recover_worker(&installation, &state, &mut job, &_lock);
        if let Ok(Some(restart)) = recovered {
            drop(_lock);
            return restart.launch(&state);
        }
        if let Err(error) = &recovered {
            job.phase = UpdatePhase::Failed;
            job.message = error.record_message();
            job.refusal = error.refusal();
            if let Err(write_error) = write_job(&state, &job) {
                eprintln!("Could not record the interrupted update's result: {write_error}");
            } else {
                restart_selected_after_worker(&installation, &state, &job, _lock);
            }
        }
        return recovered.map(drop);
    }
    let resume_stage = cfg!(target_os = "macos") && job.phase == UpdatePhase::Verifying;
    if job.id != job_id || (job.phase != UpdatePhase::Starting && !resume_stage) {
        return Err(invalid("update job is no longer pending"));
    }
    // Reserve startup until readiness or a recorded failure. Success closes
    // our copy before reopening windows; recovery closes it before restarting
    // the selected version. Neither close may unlock a serving successor.
    let mut handoff = None;
    let mut survivors = floor::Survivors::default();
    let result = perform_update(
        &installation,
        &state,
        &mut job,
        &mut handoff,
        &mut survivors,
    );
    let outcome = finish_worker(&state, &mut job, result, &mut survivors);
    #[cfg(target_os = "macos")]
    if outcome.is_err() {
        drop(survivors);
        drop(handoff);
        restart_selected_after_worker(&installation, &state, &job, _lock);
    }
    outcome
}

#[cfg(target_os = "macos")]
fn restart_selected_after_worker(
    installation: &Installation,
    state: &Path,
    job: &UpdateJob,
    worker: File,
) {
    match ready_plan::try_held_source_return(state, job, &worker) {
        Ok(true) => return,
        Ok(false) => {}
        Err(error) => eprintln!("Could not return the saved work to the selected source: {error}"),
    }
    match cutover::restart_after_worker(installation, state, job) {
        Ok(Some(restart)) => {
            drop(worker);
            if let Err(error) = restart.launch(state) {
                eprintln!("{error}");
            }
        }
        Ok(None) => {}
        Err(error) => eprintln!("Could not verify the selected daemon restart: {error}"),
    }
}

fn finish_worker(
    state: &Path,
    job: &mut UpdateJob,
    result: Result<Completion, UpdateError>,
    survivors: &mut floor::Survivors,
) -> Result<(), UpdateError> {
    let settled_failure = job.phase == UpdatePhase::Failed && result.is_err();
    job.phase = if matches!(result, Err(UpdateError::Cancelled)) {
        UpdatePhase::Cancelled
    } else if result.is_ok() {
        UpdatePhase::Complete
    } else {
        UpdatePhase::Failed
    };
    job.confirmation = None;
    job.refusal = result.as_ref().err().and_then(UpdateError::refusal);
    job.message = completion_message(&result, job, settled_failure);
    if !job.message.contains("Ended or stopped:") {
        job.message.push_str(&survivors.recovery_report());
    }
    if !job.message.contains("Current turns interrupted:") {
        job.message.push_str(&survivors.prepared_report());
    }
    job.message.push_str(&survivors.paused_report());
    let (remaining, unchecked) = survivors.report();
    if !remaining.is_empty() {
        job.message.push_str("\nStill running, not attached:\n");
        job.message.push_str(&remaining.join("\n"));
    }
    if !unchecked.is_empty() {
        job.message
            .push_str("\nStill running; attachment could not be checked:\n");
        job.message.push_str(&unchecked.join("\n"));
    }
    #[cfg(target_os = "linux")]
    let unattached = || survivors.ready_unattached();
    #[cfg(not(target_os = "linux"))]
    let unattached = unattached_after_update;
    job.in_flight = survivors.in_flight_outcomes(unattached);
    if let Err(error) = write_job(state, job) {
        if result.is_ok() {
            return Err(error);
        }
        // Preserve a typed recovery request even when its human-readable job
        // status cannot be recorded. The caller still owns handoff custody.
        eprintln!("Could not record update result: {error}");
    } else {
        retention::remember_success(state, &job.id, &job.phase);
    }
    result.map(|_| ())
}

fn completion_message(
    result: &Result<Completion, UpdateError>,
    job: &UpdateJob,
    settled_failure: bool,
) -> String {
    match result {
        Ok(Completion {
            handoff,
            pane_notes,
        }) => {
            let message = match handoff {
                Handoff::NoDaemon => NO_DAEMON_INSTALLED,
                Handoff::Served => "Update installed; saved windows reopened",
            };
            match pane_notes {
                Some(notes) => format!("{message}\n\n{notes}"),
                None => message.into(),
            }
        }
        Err(_) if settled_failure => job.message.clone(),
        Err(error) => error.record_message(),
    }
}

/// What the serving daemon recorded of the conversations its restore could
/// not reattach. A record that can't be read reports none: the fates it
/// would refine are still the reviewed ones.
fn unattached_after_update(
    #[cfg(target_os = "linux")] source: &crate::model::HostSessionProof,
) -> Vec<crate::upgrade::handoff::UnattachedSummary> {
    let read = || {
        let Some(store) = crate::upgrade::handoff::Store::existing()? else {
            return Ok(Vec::new());
        };
        #[cfg(target_os = "linux")]
        return store.unattached_from(source);
        #[cfg(not(target_os = "linux"))]
        store.unattached()
    };
    read().unwrap_or_else(|error| {
        eprintln!("Could not read the conversations the update could not reattach: {error}");
        Vec::new()
    })
}

fn perform_update(
    installation: &Installation,
    state: &Path,
    job: &mut UpdateJob,
    handoff: &mut Option<crate::daemon::lease_handoff::LeaseHandoff>,
    survivors: &mut floor::Survivors,
) -> Result<Completion, UpdateError> {
    let request_bytes = read_private(
        &state.join(format!("{}.request", job.id)),
        SMALL_ASSET_LIMIT,
    )?;
    let request: UpdateRequest = serde_json::from_slice(&request_bytes)?;
    #[cfg(target_os = "macos")]
    let request_digest: [u8; 32] = Sha256::digest(&request_bytes).into();
    let terminal = matches!(request, UpdateRequest::ReleaseFromTerminal(_));
    #[cfg(target_os = "macos")]
    if job.phase == UpdatePhase::Verifying {
        let (UpdateRequest::Release(release) | UpdateRequest::ReleaseFromTerminal(release)) =
            &request
        else {
            return Err(invalid(
                "Only a verified release can transfer its update worker",
            ));
        };
        let candidate = release_stage::resume(installation, state, job, release, &request_digest)?;
        return installed::perform(
            installation,
            state,
            job,
            installed::Candidate::Release(&candidate),
            handoff,
            survivors,
            if terminal {
                installed::Origin::Terminal {
                    window_owner_bin: None,
                }
            } else {
                installed::Origin::Window
            },
        );
    }
    let selected = match request {
        UpdateRequest::Release(release) | UpdateRequest::ReleaseFromTerminal(release) => {
            Installation::detect()?;
            release
        }
        UpdateRequest::Installed { root } => {
            return installed::perform(
                installation,
                state,
                job,
                installed::Candidate::Local(&root),
                handoff,
                survivors,
                installed::Origin::Window,
            );
        }
        UpdateRequest::InstalledFromTerminal {
            root,
            window_owner_bin,
        } => {
            return installed::perform(
                installation,
                state,
                job,
                installed::Candidate::Local(&root),
                handoff,
                survivors,
                installed::Origin::Terminal {
                    window_owner_bin: window_owner_bin.as_deref(),
                },
            );
        }
    };
    let cancellation = CancellationToken::for_job(state, &job.id)?;
    let feed = feed::Feed::configured().map_err(invalid)?;
    let release = match selected.required_protocol {
        Some(protocol) if cfg!(target_os = "macos") => {
            feed.macos_for_protocol(&selected.version, protocol, &cancellation)?
        }
        Some(_) => return Err(invalid("The required release is for Apple Silicon")),
        None => feed.release(&selected.version, &cancellation)?,
    };
    if release != selected || !is_newer(&release.version, &installation.version)? {
        return Err(invalid(
            "selected release changed or is no longer an upgrade; check again",
        ));
    }
    set_phase(
        state,
        job,
        UpdatePhase::Downloading,
        "Downloading the release",
    )?;
    let assets = feed.verified_assets(&release, &cancellation)?;
    set_phase(
        state,
        job,
        UpdatePhase::Verifying,
        "Verifying the downloaded release",
    )?;
    #[cfg(target_os = "macos")]
    if cfg!(target_os = "macos") {
        return release_stage::extract_and_exec(
            installation,
            state,
            job,
            &release,
            request_digest,
            &assets,
            &cancellation,
        );
    }
    let feed::VerifiedAssets {
        installer,
        archive,
        checksums,
    } = assets;
    let target_root = installation.prefix.join("versions").join(&release.version);
    let target_daemon = target_root.join("bin/cagentsd");
    let supports_prepared = preflight_candidate_preparation(&installer).is_ok();
    let archive_digest: String = release
        .archive
        .sha256
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    // Extract the verified release ONCE while windows remain open and
    // interactive, then probe the CLI, daemon digest, and first-frame UI
    // directly from the prepared tree instead of re-decompressing the tarball.
    let (staged, daemon_digest, prepared_ui_digest) = if supports_prepared {
        let guard = crate::instance::UiUpdateGuard::acquire_waiting(UPDATE_GUARD_WAIT)?;
        run_installer(
            installation,
            &release,
            &installer,
            &archive,
            &checksums,
            false,
            &guard,
            None,
            &job.id,
            survivors,
            true,
            false,
        )?;
        let (cli_file, _) =
            candidate::open_prepared_binary(&target_root.join("bin/cagents"), None)?;
        let staged = candidate::Staged::from_file(
            cli_file,
            release.version.clone(),
            archive_digest,
            &cancellation,
        )?;
        let (_, daemon_digest) = candidate::open_prepared_binary(&target_daemon, None)?;
        let (_, ui_digest) =
            candidate::open_prepared_binary(&target_root.join("bin/cagents-ui"), None)?;
        drop(guard);
        (staged, daemon_digest, Some(ui_digest))
    } else {
        let (staged, daemon_digest) =
            candidate::Staged::from_archive(&release, &archive, &cancellation)?;
        (staged, daemon_digest, None)
    };
    let (source_protocol, _) = source::inspect_identity(None)?;
    if staged.identity.protocol == source_protocol {
        staged.verify_compatible_handshake(&cancellation)?;
    }
    let inspection = reconcile_saved_sources(staged.identity.protocol, false)?;
    let context = ReviewContext::capture(&installation.version, None)?;
    let mut turns = source::TurnReview::default();
    let mut observe = |policy| {
        Installation::detect()?;
        turns.apply(observe_impact(&staged.identity, policy)?)
    };
    let (confirmed, drain) = confirmation::wait_draining(state, job, terminal, |policy| {
        Ok(context.apply(observe(policy)?.with_inspection(&inspection)))
    })?;
    if confirmed.replaces_daemon {
        // Recovery may need to carry high-numbered descriptors through the
        // release installer. Establish its shell support before the source
        // receives any shutdown request.
        preflight_recovery_shell(Path::new("/bin/bash"))?;
        if !supports_prepared {
            preflight_candidate_preparation(&installer)?;
        }
    }
    let mut recovery = recovery::Context::default();
    recovery.capture(state, job)?;
    let mut guard = crate::instance::UiUpdateGuard::acquire_waiting(UPDATE_GUARD_WAIT)?;
    // The launch fence now holds new work, as the drain did until here.
    drop(drain);
    confirmation::check_cancelled(state, job)?;
    #[cfg(target_os = "linux")]
    guard.capture_window_displays()?;
    let native_startup_verified = windows::verify_candidate(
        state,
        job,
        guard.has_running_windows()?,
        &cancellation,
        || {
            if let Some(expected_ui_digest) = prepared_ui_digest.as_deref() {
                candidate::open_prepared_binary(
                    &target_root.join("bin/cagents-ui"),
                    Some(expected_ui_digest),
                )
                .map(|(file, _)| file)
            } else {
                candidate::archive_binary(&release, &archive, "cagents-ui", &cancellation)
            }
        },
        #[cfg(target_os = "linux")]
        guard.window_displays(),
    )?;
    set_phase(
        state,
        job,
        UpdatePhase::ClosingWindows,
        "Saving and closing all application windows",
    )?;
    confirmation::check_before_window_preparation(state, job, || {
        confirmation::check_window_checkpoint(terminal, &confirmed)
    })?;
    let prepared_slots = guard.prepare_windows(Duration::from_secs(45))?;
    if native_startup_verified {
        windows::remember_slots(
            state,
            job,
            prepared_slots,
            recovery.retained_source(confirmed.replaces_daemon),
            #[cfg(target_os = "linux")]
            guard.window_displays().cloned(),
        )?;
    }
    // The build these windows run, to return to if the new one cannot open.
    let previous = installation.prefix.join("current").canonicalize()?;
    // The daemon serving these windows; one still serving after the install
    // is one they already spoke to, whichever version directory it runs from.
    let daemon_before = crate::daemon::running_executable().ok().flatten();
    {
        let inspected = crate::install_guard::preflight_source_panes(
            &guard,
            confirmed
                .daemon
                .as_ref()
                .map(|daemon| daemon.capability.proof.clone()),
            confirmed.replaces_daemon,
        )?;
        let latest = observe(
            confirmed
                .daemon
                .as_ref()
                .map_or(impact::Policy::WhenIdle, |daemon| daemon.policy),
        )
        .map_err(io::Error::other)?
        .with_inspection(&inspected);
        if !pane_inspection_remains_covered(&confirmed, &context.apply(latest)) {
            return Err(invalid(
                "Session ownership changed during pane inspection; existing windows were kept open",
            ));
        }
    }
    #[cfg(target_os = "linux")]
    let mut candidate_launch_dispatched = false;
    let mut install_result = (|| {
        recovery.shutdown_requested = confirmed.replaces_daemon;
        if let Some(daemon) = &confirmed.daemon
            && recovery.census.as_ref().and_then(|c| c.source.as_ref())
                != Some(&daemon.capability.proof)
        {
            return Err(invalid(
                "The census belongs to a different source; shutdown was not requested",
            ));
        }
        floor::quiesce(
            state,
            job,
            &confirmed,
            terminal,
            |policy| Ok(context.apply(observe(policy)?.with_inspection(&inspection))),
            handoff,
            survivors,
            &mut guard,
        )?;
        if confirmed.replaces_daemon {
            survivors.authorize_successor(
                &target_daemon,
                Some(&daemon_digest),
                handoff.as_ref(),
            )?;
        }
        confirmation::prepared(state, job)?;
        guard.close_remaining_prepared_windows(Duration::from_secs(45))?;
        Installation::detect()?;
        set_phase(
            state,
            job,
            UpdatePhase::Installing,
            "Checkpointing sessions and switching the installation",
        )?;
        #[cfg(target_os = "linux")]
        if handoff.is_some() {
            linux_handoff::arm(
                state,
                job,
                &target_daemon,
                &recovery,
                &guard,
                None,
                survivors,
            )?;
        }
        #[cfg(target_os = "linux")]
        {
            candidate_launch_dispatched = confirmed.replaces_daemon || confirmed.daemon.is_none();
        }
        run_installer(
            installation,
            &release,
            &installer,
            &archive,
            &checksums,
            confirmed.replaces_daemon,
            &guard,
            handoff.as_ref(),
            &job.id,
            survivors,
            false,
            supports_prepared,
        )?;
        Ok(())
    })();
    announce_primary_failure(&install_result);
    let recovery_result = finish_handoff(
        installation,
        state,
        job,
        &mut install_result,
        handoff,
        &recovery,
        survivors,
        &guard,
    );
    #[cfg(target_os = "linux")]
    let recovery_result = match recovery_result {
        Err(error)
            if windows::successor_may_hold_launch_fence(
                &installation.prefix,
                &target_root,
                candidate_launch_dispatched,
                crate::daemon::running_executable()
                    .ok()
                    .flatten()
                    .as_deref(),
            ) =>
        {
            survivors.finish_failed_window_handoff(handoff);
            return windows::reopen_failed_successor(
                state,
                job,
                &target_root,
                recovery.census.as_ref(),
                guard,
                error,
                None,
            );
        }
        result => result,
    };
    let recording_error = recording_error_before_reopen(recovery_result)?;
    let slots = guard.reopened_slots();
    let reopen_result = guard
        .relaunch_closed_windows(&installation.prefix.join("current/bin/cagents-ui"))
        .map_err(UpdateError::from);
    // A build that cannot open a single window must not leave the person
    // with none. While the daemon is still the previous build's, that build
    // matches it, so it takes the installation back and reopens the windows.
    let restored = match &reopen_result {
        Err(error)
            if restores_previous_build(
                install_result.is_ok(),
                confirmed.replaces_daemon,
                &slots,
                daemon_before.as_deref(),
                crate::daemon::running_executable()
                    .ok()
                    .flatten()
                    .as_deref(),
            ) =>
        {
            eprintln!(
                "cagents {} could not open its window: {error}",
                release.version
            );
            let candidate = installation.prefix.join("versions").join(&release.version);
            Some(restore_previous_build(
                &installation.prefix,
                &candidate,
                &previous,
                &slots,
                #[cfg(target_os = "linux")]
                (state, job),
            ))
        }
        _ => None,
    };
    let handoff_kind = recording_error.map_or_else(
        || {
            verify_reopened_service(
                &recovery,
                state,
                job,
                install_result.is_ok().then_some(survivors),
                reopen_result.is_ok(),
            )
        },
        Err,
    );
    let (new, old) = (&release.version, &installation.version);
    match restored {
        Some(Ok(Ok(()))) => {
            handoff_kind.or_else(|error| report_recovery_failure(state, job, error))?;
            // The phase in progress no longer describes anything.
            job.message.clear();
            return report_recovery_failure(
                state,
                job,
                invalid(format!(
                    "cagents {new} could not start, so cagents {old} was put back and your windows reopened with it. Agents and terminals kept running."
                )),
            );
        }
        Some(Ok(Err(error))) => {
            handoff_kind.or_else(|error| report_recovery_failure(state, job, error))?;
            eprintln!("cagents {old} could not reopen the windows: {error}");
            job.message.clear();
            return report_recovery_failure(
                state,
                job,
                invalid(format!(
                    "cagents {new} could not start, so cagents {old} was put back, but its windows did not reopen either. Run `cagents ui` to open them. Agents and terminals kept running."
                )),
            );
        }
        Some(Err(error)) => eprintln!("Could not put back cagents {old}: {error}"),
        None => (),
    }
    finish_reopening_windows(state, job, install_result, handoff_kind, reopen_result)
}

fn finish_reopening_windows(
    state: &Path,
    job: &mut UpdateJob,
    install_result: Result<(), UpdateError>,
    handoff: Result<Handoff, UpdateError>,
    reopened: Result<Option<String>, UpdateError>,
) -> Result<Completion, UpdateError> {
    let pane_notes = match reopened {
        Ok(notes) => notes,
        Err(error) => {
            let error = if install_result.is_ok() {
                job.message.clear();
                windows::reopen_failure(state, job, error)
            } else {
                windows::unrecorded_reopen_failure(error)
            };
            let error = match handoff {
                Ok(_) => error,
                Err(service) => invalid(format!("{error} {service}")),
            };
            return report_recovery_failure(state, job, error);
        }
    };
    let handoff = handoff.or_else(|error| report_recovery_failure(state, job, error))?;
    install_result.map(|()| Completion {
        handoff,
        pane_notes,
    })
}

/// Whether an installed update whose windows did not reopen goes back to the
/// build those windows ran: only when it installed, closed windows that all
/// failed to reopen, and the daemon that served them still serves. A daemon
/// the update started, even at the same protocol, may have moved the store on.
fn restores_previous_build(
    installed: bool,
    replaced_daemon: bool,
    slots: &[String],
    daemon_before: Option<&Path>,
    daemon_after: Option<&Path>,
) -> bool {
    installed
        && !replaced_daemon
        && !slots.is_empty()
        && daemon_before.is_some()
        && daemon_before == daemon_after
}

/// Point the installation back at `previous` and reopen `slots` with its
/// application, unless a window of the new build did open after all. The
/// outer error means the installation was left as it was; the inner one that
/// it was put back but the windows did not reopen.
fn restore_previous_build(
    prefix: &Path,
    candidate: &Path,
    previous: &Path,
    slots: &[String],
    #[cfg(target_os = "linux")] (state, job): (&Path, &UpdateJob),
) -> Result<io::Result<()>, UpdateError> {
    // A window or daemon starting this moment holds the launch fence briefly.
    let deadline = Instant::now() + Duration::from_secs(2);
    let guard = loop {
        match crate::instance::UiUpdateGuard::acquire() {
            Ok(guard) => break guard,
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(50));
            }
            Err(error) => return Err(error.into()),
        }
    };
    if guard.has_running_windows()? {
        return Err(invalid("a window of the new build is open"));
    }
    #[cfg(target_os = "linux")]
    let mut guard = guard;
    #[cfg(target_os = "linux")]
    windows::restore_displays(&mut guard, state, job, slots)?;
    installed::restore_current(prefix, &candidate.canonicalize()?, previous)?;
    Ok(guard.relaunch_windows(slots, &previous.join("bin/cagents-ui")))
}

fn verify_reopened_service(
    recovery: &recovery::Context,
    state: &Path,
    job: &UpdateJob,
    successor: Option<&mut floor::Survivors>,
    windows_ready: bool,
) -> Result<Handoff, UpdateError> {
    let census = recovery
        .census
        .as_ref()
        .ok_or_else(|| invalid("No pre-update census exists; recovery readiness is unverified"))?;
    let absence = (!recovery.shutdown_requested && census.source.is_none())
        .then(|| census.verify_absence().ok())
        .flatten();
    let (receipt, recording_error) = if let Some(absence) = absence {
        (absence, None)
    } else {
        let target = state
            .parent()
            .ok_or_else(|| invalid("Update state has no installation root"))?
            .join("versions")
            .join(&job.version);
        let recorded = if windows_ready {
            census.verify_with_target_retiring(&target, state, &job.id)
        } else {
            census.verify_with_target(&target, state, &job.id)
        };
        match recorded {
            Ok(receipt) => (receipt, None),
            #[cfg(target_os = "linux")]
            Err(error) => (census.verify_with_target_transient(&target)?, Some(error)),
            #[cfg(not(target_os = "linux"))]
            Err(error) => return Err(error),
        }
    };
    if receipt.usable()
        && let Some(successor) = successor
    {
        successor.confirm_successor(&receipt)?;
        successor.record_verified_pauses(&receipt.outcome, |id| census.has_recorded_chat(*id));
    }
    if let Some(error) =
        recording_error.or_else(|| receipt.save(&recovery::outcome_path(state, &job.id)).err())
    {
        return finish_recording_recovery(&receipt, vec![error.to_string()]);
    }
    if matches!(receipt.outcome, recovery::Outcome::NoSource) {
        Ok(Handoff::NoDaemon)
    } else if receipt.usable() {
        Ok(Handoff::Served)
    } else {
        Err(receipt.failure())
    }
}

struct ReviewContext {
    from_version: String,
    windows: usize,
}

impl ReviewContext {
    fn capture(
        selected_version: &str,
        window_owner_bin: Option<&Path>,
    ) -> Result<Self, UpdateError> {
        let guard = crate::instance::UiUpdateGuard::acquire_waiting(UPDATE_GUARD_WAIT)?;
        let windows = guard.verified_windows()?;
        let layout = locate(&crate::process::current_executable()?)?;
        if let Some(expected) = window_owner_bin {
            verify_installed_window_owner(&layout, expected, &windows)?;
        }
        let from_version = installed_daemon_owner(&layout)?
            .map(|owner| owner.version)
            .or_else(|| {
                windows
                    .first()
                    .and_then(|window| locate(&window.executable).ok().map(|layout| layout.version))
            })
            .unwrap_or_else(|| selected_version.to_owned());
        Ok(Self {
            from_version,
            windows: windows.len(),
        })
    }

    fn apply(&self, mut preview: impact::Preview) -> impact::Preview {
        preview.from_version = self.from_version.clone();
        preview.windows = self.windows;
        preview
    }
}

fn verify_installed_window_owner(
    layout: &InstallLayout,
    expected: &Path,
    windows: &[crate::instance::VerifiedWindow],
) -> Result<(), UpdateError> {
    if crate::install_guard::window_owner_bin(&layout.prefix, windows)?.as_deref() != Some(expected)
    {
        return Err(invalid(
            "The application windows changed; review the staged update again",
        ));
    }
    Ok(())
}

/// Invoke only the matched host implementation: SQLite stays out of the CLI
/// graph, and an older helper must refuse its unknown option before admission.
pub(crate) fn inspect_source_panes(
    guard: &crate::instance::UiUpdateGuard,
    proof: Option<crate::model::HostSessionProof>,
    require_resumable: bool,
) -> Result<source_inspection::SourceInspection, UpdateError> {
    inspect_source_panes_mode(guard, proof, require_resumable, false)
}

/// Check whether post-window-preparation pane inspection still remains covered
/// by `confirmed` consent. Benign background churn (finished turns, idle actor
/// retirement, closed tabs, cleared blockers, or new non-blocking sessions that
/// continue/resume cleanly) does not abort the update; any newly blocking,
/// newly disrupted, or owner-changed session still requires re-confirmation.
pub(super) fn pane_inspection_remains_covered(
    confirmed: &impact::Preview,
    observed: &impact::Preview,
) -> bool {
    if confirmed.covers(observed) {
        return true;
    }
    if confirmed.candidate != observed.candidate
        || confirmed.replaces_daemon != observed.replaces_daemon
    {
        return false;
    }
    // Reject any newly blocked console capability.
    for (id, review) in &observed.labels.details.console_capabilities {
        if review.capability == source_inspection::ConsoleCapability::Blocked
            && !confirmed
                .labels
                .details
                .console_capabilities
                .get(id)
                .is_some_and(|prev| {
                    prev.capability == source_inspection::ConsoleCapability::Blocked
                })
        {
            return false;
        }
    }
    // Reject any newly stopped panes or windows beyond those already reviewed.
    for pane in &observed.stopped {
        if !confirmed.stopped.iter().any(|prev| {
            prev.pane == pane.pane
                && prev.kind == pane.kind
                && prev.reason == pane.reason
                && prev.recovery == pane.recovery
        }) {
            return false;
        }
    }
    for window in &observed.stopped_windows {
        if !confirmed.stopped_windows.iter().any(|prev| {
            prev.window == window.window
                && prev.reason == window.reason
                && prev.recovery == window.recovery
        }) {
            return false;
        }
    }
    match (&confirmed.daemon, &observed.daemon) {
        (None, None) => true,
        (Some(prev), Some(cur)) => {
            if prev.policy != cur.policy || prev.capability.proof != cur.capability.proof {
                return false;
            }
            // Blockers disappearing is benign; a newly introduced blocker requires review.
            if cur
                .blockers
                .iter()
                .any(|blocker| !prev.blockers.contains(blocker))
            {
                return false;
            }
            // Reject duplicate (id, kind) entries in observed sessions.
            let mut seen = std::collections::BTreeSet::new();
            for session in &cur.sessions {
                if !seen.insert((session.id, session.kind)) {
                    return false;
                }
            }
            // Partition observed sessions into those already reviewed (validated
            // through DaemonImpact::covers so every consent invariant—identity,
            // input_only_consent, agent-run warnings, subagents—stays intact)
            // and newly appeared sessions (only benign Continues/Resumes with
            // no unconfirmed agent-run warning and no interrupted subagents).
            let prev_keys: std::collections::BTreeSet<_> = prev
                .sessions
                .iter()
                .map(|session| (session.id, session.kind))
                .collect();
            let mut cur_existing_sessions = Vec::new();
            for session in &cur.sessions {
                if prev_keys.contains(&(session.id, session.kind)) {
                    cur_existing_sessions.push(session.clone());
                } else if !matches!(
                    session.disposition,
                    impact::Disposition::Continues | impact::Disposition::Resumes
                ) || session.reason.unconfirmed_agent_run()
                    || !session.interrupted_subagents.is_empty()
                {
                    return false;
                }
            }
            let cur_existing_keys: std::collections::BTreeSet<_> = cur_existing_sessions
                .iter()
                .map(|session| (session.id, session.kind))
                .collect();
            let mut prev_subset = prev.clone();
            prev_subset
                .sessions
                .retain(|session| cur_existing_keys.contains(&(session.id, session.kind)));
            prev_subset.blockers.clone_from(&cur.blockers);
            let mut cur_existing = cur.clone();
            cur_existing.sessions = cur_existing_sessions;
            prev_subset.covers(&cur_existing)
        }
        _ => false,
    }
}

// Recover only already-owned providers before publishing the inventory the
// user will consent to. Never expand consent after windows have prepared.
fn reconcile_saved_sources(
    destination_protocol: u16,
    replaces_compatible_daemon: bool,
) -> Result<source_inspection::SourceInspection, UpdateError> {
    let guard = crate::instance::UiUpdateGuard::acquire_waiting(UPDATE_GUARD_WAIT)?;
    let (protocol, proof) = source::inspect_identity(None)?;
    inspect_source_panes_mode(
        &guard,
        proof,
        protocol != destination_protocol || replaces_compatible_daemon,
        true,
    )
}

fn inspect_source_panes_mode(
    guard: &crate::instance::UiUpdateGuard,
    proof: Option<crate::model::HostSessionProof>,
    require_resumable: bool,
    reconcile_retained: bool,
) -> Result<source_inspection::SourceInspection, UpdateError> {
    let (protocol, proof) = source::inspect_identity(proof.as_ref())?;
    let helper = crate::companion::Product::Daemon.beside(&crate::process::current_executable()?)?;
    let before = fs::symlink_metadata(&helper)?;
    if !before.is_file()
        || !crate::install_guard::trusted_executable_owner(before.uid())
        || before.mode() & 0o022 != 0
    {
        return Err(invalid(
            "The matched source inspector is unavailable; source windows remain usable",
        ));
    }
    let request = crate::install_guard::SourceInspectionRequest {
        protocol,
        proof,
        require_resumable,
        reconcile_retained,
    };
    let mut command = Command::new(&helper);
    crate::install_guard::sanitize_child_environment(&mut command);
    command.args([
        "--inspect-upgrade-source",
        &serde_json::to_string(&request)?,
    ]);
    guard.inherit_for_install(&mut command)?;
    let mut output = bounded_command(
        &mut command,
        "source pane inspection (windows remain open)",
        JOB_STATE_LIMIT,
        Duration::from_secs(35),
        &CancellationToken::new(),
    )?;
    let after = fs::symlink_metadata(helper)?;
    if before.dev() != after.dev()
        || before.ino() != after.ino()
        || before.len() != after.len()
        || before.mtime() != after.mtime()
        || before.mtime_nsec() != after.mtime_nsec()
        || before.ctime() != after.ctime()
        || before.ctime_nsec() != after.ctime_nsec()
    {
        return Err(invalid(
            "The source inspector changed during inspection; source windows remain usable",
        ));
    }
    let result: Result<source_inspection::SourceInspection, String> =
        serde_json::from_reader(&mut output)?;
    let inspection = result.map_err(invalid)?;
    let (current_protocol, current_proof) = source::inspect_identity(request.proof.as_ref())?;
    if current_protocol != request.protocol || current_proof != request.proof {
        return Err(invalid(
            "Source ownership changed during pane inspection; source windows remain usable",
        ));
    }
    Ok(inspection)
}

/// Probe only a fixed, owned companion beside an authenticated editor process.
/// No daemon startup command or inherited installer authority is passed.
pub(crate) fn companion_protocol(executable: &Path) -> Result<u16, UpdateError> {
    owned_cli_protocol(
        executable,
        CEDITOR_COMPANION,
        "editor companion protocol check",
    )
}

const CEDITOR_COMPANION: &str = "Ceditor's companion";

pub(crate) fn owned_cli_protocol(
    executable: &Path,
    subject: &str,
    operation: &'static str,
) -> Result<u16, UpdateError> {
    let mut command = Command::new(executable);
    command.args(["--json", "daemon", "protocol-version"]);
    let envelope = companion_read(command, subject, operation, &CancellationToken::new(), None)?;
    envelope
        .get("data")
        .and_then(|data| data.get("protocol_version"))
        .and_then(serde_json::Value::as_u64)
        .and_then(|version| u16::try_from(version).ok())
        .filter(|version| *version > 0)
        .ok_or_else(|| invalid(format!("{subject} did not report a valid protocol")))
}

pub(crate) fn companion_identity(
    executable: &Path,
) -> Result<(String, Option<String>), UpdateError> {
    // `daemon status` reports the compiled instance even when stopped. Give it
    // a fresh nonexistent runtime, so it cannot contact production or start a
    // service. This also works with older unmarked companion sets.
    let isolated = std::env::temp_dir().join(format!(
        "cagents-namespace-inspect-{}",
        uuid::Uuid::new_v4()
    ));
    let mut command = Command::new(executable);
    command
        .args(["--json", "daemon", "status"])
        .env("XDG_RUNTIME_DIR", isolated);
    let envelope = companion_read(
        command,
        CEDITOR_COMPANION,
        "editor companion instance check",
        &CancellationToken::new(),
        None,
    )?;
    match envelope
        .get("data")
        .and_then(|data| data.get("instance"))
        .and_then(serde_json::Value::as_str)
    {
        Some(instance @ ("production" | "development")) => Ok((
            instance.into(),
            envelope
                .get("data")
                .and_then(|data| data.get("cli_version"))
                .and_then(serde_json::Value::as_str)
                .filter(|version| !version.is_empty())
                .map(str::to_owned),
        )),
        _ => Err(invalid(
            "Ceditor's companion has no verifiable application instance",
        )),
    }
}

fn companion_read(
    mut command: Command,
    subject: &str,
    operation: &'static str,
    cancellation: &CancellationToken,
    expected: Option<&fs::Metadata>,
) -> Result<serde_json::Value, UpdateError> {
    let before = fs::symlink_metadata(command.get_program())?;
    if !before.is_file()
        || !crate::install_guard::trusted_executable_owner(before.uid())
        || before.mode() & 0o022 != 0
    {
        return Err(invalid(format!("{subject} is not an owned executable")));
    }
    if expected.is_some_and(|expected| !same_companion_executable(expected, &before)) {
        return Err(invalid(format!("{subject} changed before preflight")));
    }
    crate::install_guard::sanitize_child_environment(&mut command);
    command.env_remove(crate::agent_execution::AUTHORITY_ENV);
    let mut output = bounded_command(
        &mut command,
        operation,
        SMALL_ASSET_LIMIT,
        Duration::from_secs(5),
        cancellation,
    )?;
    let after = fs::symlink_metadata(command.get_program())?;
    if !same_companion_executable(&before, &after) {
        return Err(invalid(format!("{subject} changed during preflight")));
    }
    Ok(serde_json::from_reader(&mut output)?)
}

fn same_companion_executable(before: &fs::Metadata, after: &fs::Metadata) -> bool {
    before.dev() == after.dev()
        && before.ino() == after.ino()
        && before.len() == after.len()
        && before.mtime() == after.mtime()
        && before.mtime_nsec() == after.mtime_nsec()
        && before.ctime() == after.ctime()
        && before.ctime_nsec() == after.ctime_nsec()
        && before.uid() == after.uid()
        && before.mode() == after.mode()
}

fn observe_impact(
    candidate: &impact::Candidate,
    policy: impact::Policy,
) -> Result<impact::Preview, UpdateError> {
    let socket = crate::terminal_ipc::daemon_socket_path()?;
    let mut client = match source::Client::connect(&socket) {
        Ok(client) => Some(client),
        Err(crate::control::ControlError::Connect(error))
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            let paths = crate::daemon::RuntimePaths::discover()
                .map_err(|error| invalid(error.to_string()))?;
            if crate::daemon::HostLease::is_held(&paths)
                .map_err(|error| invalid(error.to_string()))?
            {
                return Err(invalid(
                    "The terminal service is starting or stopping; retry the update preview shortly",
                ));
            }
            None
        }
        Err(error) => return Err(invalid(error.to_string())),
    };
    let replaces_daemon = client
        .as_ref()
        .is_some_and(|client| candidate.protocol != client.protocol());
    let daemon = if replaces_daemon {
        Some(
            client
                .as_mut()
                .expect("connected above")
                .upgrade_impact(policy)
                .map_err(|error| invalid(error.to_string()))?,
        )
    } else {
        None
    };
    Ok(impact::Preview {
        from_version: String::new(),
        windows: 0,
        stopped: Vec::new(),
        stopped_windows: Vec::new(),
        labels: Default::default(),
        editors: crate::install_guard::editor_companions(),
        candidate: candidate.clone(),
        replaces_daemon,
        daemon,
    })
}

use handoff::wait_daemon_stopped;

/// Recovery windows may autostart the old version. Publish failure before
/// allowing that start, rather than keeping the runtime reserved until reopen.
fn record_handoff_failure(
    state: &Path,
    job: &mut UpdateJob,
    result: &Result<(), UpdateError>,
    handoff: &mut Option<crate::daemon::lease_handoff::LeaseHandoff>,
    recovery_report: &str,
    prepared_report: &str,
) -> Result<(), UpdateError> {
    if let Err(error) = result {
        record_primary_failure(job, error, recovery_report, prepared_report);
        write_job(state, job)?;
        drop(handoff.take());
    }
    Ok(())
}

/// Print why the update failed, before any rollback or recovery text, so the
/// log always leads with the cause. Call once, where the result is settled.
fn announce_primary_failure(result: &Result<(), UpdateError>) {
    if let Err(error) = result {
        eprintln!("{error}");
    }
}

/// Lead the job's message with the failure that stopped the update. Recovery
/// reports are appended to it and never replace it.
fn record_primary_failure(
    job: &mut UpdateJob,
    error: &UpdateError,
    recovery_report: &str,
    prepared_report: &str,
) {
    job.phase = if matches!(error, UpdateError::Cancelled) {
        UpdatePhase::Cancelled
    } else {
        UpdatePhase::Failed
    };
    job.confirmation = None;
    job.refusal = error.refusal();
    job.message = error.record_message();
    if !job.message.contains("Ended or stopped:") {
        job.message.push_str(recovery_report);
    }
    if !job.message.contains("Current turns interrupted:") {
        job.message.push_str(prepared_report);
    }
}

/// Settle the reservation before reopening clients. The worker, including a
/// headless update with no windows, owns restarting the selected installation.
fn finish_handoff(
    installation: &Installation,
    state: &Path,
    job: &mut UpdateJob,
    result: &mut Result<(), UpdateError>,
    handoff: &mut Option<crate::daemon::lease_handoff::LeaseHandoff>,
    recovery: &recovery::Context,
    survivors: &mut floor::Survivors,
    guard: &crate::instance::UiUpdateGuard,
) -> Result<Handoff, UpdateError> {
    let needed =
        recovery.shutdown_requested || handoff.is_some() || survivors.needs_daemon_recovery();
    if let Err(error) = result {
        record_primary_failure(
            job,
            error,
            &survivors.recovery_report(),
            &survivors.prepared_report(),
        );
    }
    let Some(census) = recovery.census.as_ref() else {
        if needed || result.is_ok() {
            return report_recovery_failure(
                state,
                job,
                invalid(
                    "No pre-update terminal census exists. Readiness and surviving terminals are unverified. Keep saved panes and inspect `cagents --no-start terminal list` before retrying.",
                ),
            );
        }
        record_handoff_failure(
            state,
            job,
            result,
            handoff,
            &survivors.recovery_report(),
            &survivors.prepared_report(),
        )?;
        return Ok(Handoff::Served);
    };
    let outcome_path = recovery::outcome_path(state, &job.id);
    let target = installation.prefix.join("versions").join(&job.version);
    // Persistence is subordinate to restoring service. Keep recording errors
    // separate so disk-full or an unwritable job directory cannot suppress the
    // one permitted start after shutdown has already been requested.
    let mut recording_errors = Vec::new();
    let mut verified = probe_recovery(census, &target, state, &job.id, &mut recording_errors)?;
    #[cfg(target_os = "linux")]
    survivors.observe_restored_work(&verified);
    if !needed
        && census.source.is_none()
        && let Ok(absence) = census.verify_absence()
    {
        // A file-only installation did not remove a daemon. Verified absence
        // is a separate outcome, never readiness or preservation of a service.
        recording_errors.extend(absence.save(&outcome_path).err().map(|e| e.to_string()));
        let recorded = record_handoff_failure(
            state,
            job,
            result,
            handoff,
            &survivors.recovery_report(),
            &survivors.prepared_report(),
        );
        recording_errors.extend(recorded.err().map(|e| e.to_string()));
        if result.is_ok() {
            job.message = NO_DAEMON_INSTALLED.into();
            recording_errors.extend(write_job(state, job).err().map(|e| e.to_string()));
        }
        if !recording_errors.is_empty() {
            return report_recovery_failure(
                state,
                job,
                invalid(format!(
                    "No daemon was serving, but the update could not record that result: {}",
                    recording_errors.join("; ")
                )),
            );
        }
        return Ok(Handoff::NoDaemon);
    }
    if verified.usable() {
        let saved = verified.save(&outcome_path);
        let recorded = record_handoff_failure(
            state,
            job,
            result,
            handoff,
            &survivors.recovery_report(),
            &survivors.prepared_report(),
        );
        drop(handoff.take());
        survivors.release_recovery_reservation();
        recording_errors.extend(saved.err().map(|e| e.to_string()));
        recording_errors.extend(recorded.err().map(|e| e.to_string()));
        if require_successor(job, result, survivors, &verified) {
            recording_errors.extend(write_job(state, job).err().map(|e| e.to_string()));
        }
        return finish_recording_recovery(&verified, recording_errors);
    }
    if needed {
        let permission = match census.inspect_restart() {
            Ok(p) => p,
            Err(error) => {
                let receipt = census.unverified(error.to_string())?;
                if let Err(error) = receipt.save(&outcome_path) {
                    eprintln!("Could not save recovery proof: {error}");
                }
                return report_recovery_failure(state, job, receipt.failure());
            }
        };
        if let Some(mut required) = permission.target_required() {
            // This worker cannot consume Prepared. Hand custody back for the
            // explicit target recovery command, closing only our duplicates;
            // never LOCK_UN an open-file description shared with a daemon.
            drop(handoff.take());
            survivors.release_recovery_reservation();
            if let Err(error) = permission.save(&outcome_path) {
                eprintln!("Could not save target recovery request: {error}");
            }
            let original = recovery::census_path(state, &job.id);
            match recovery::pending_command_scope(&original) {
                Ok(Some(scope)) => {
                    if scope.pending.checkpoint_hash != required.checkpoint_digest
                        || scope.pending.source != required.source
                    {
                        return report_recovery_failure(
                            state,
                            job,
                            invalid(
                                "The Prepared checkpoint changed before target recovery; keep the retained evidence and inspect it before recovering",
                            ),
                        );
                    }
                    required.recovery_command = Some(
                        scope
                            .pending
                            .command(&target.join("bin/cagents"), scope.original),
                    );
                }
                Ok(None) => {
                    return report_recovery_failure(
                        state,
                        job,
                        invalid(
                            "The Prepared checkpoint disappeared before target recovery; inspect the retained update evidence before restarting",
                        ),
                    );
                }
                Err(error) => {
                    return report_recovery_failure(
                        state,
                        job,
                        invalid(format!(
                            "The original recovery census could not be retained: {error}. Keep {} and the Prepared checkpoint; the previous build was not restarted",
                            original.display()
                        )),
                    );
                }
            }
            return report_recovery_failure(
                state,
                job,
                UpdateError::TargetRecoveryRequired(Box::new(required)),
            );
        }
    }
    // Protocol rejection or a failed verifier is not proof that the socket is
    // dead. Preserve any listener rather than starting a competing daemon.
    let socket_has_listener = crate::terminal_ipc::daemon_socket_path()
        .ok()
        .is_some_and(|p| crate::descriptor::connect_settled(p).is_ok());
    if verified.has_listener() || socket_has_listener {
        if let Err(error) = verified.save(&outcome_path) {
            eprintln!("Could not save recovery proof: {error}");
        }
        return report_recovery_failure(state, job, verified.failure());
    }
    if needed {
        if let Err(error) = survivors.require_normal_restart() {
            return report_recovery_failure(state, job, error);
        }
        // The restarted daemon refuses to serve beside a half-exited window.
        // Settle windows while this job still holds the startup reservation.
        let settled = guard.settle_committed_windows();
        if let Err(error) = &settled
            && error.kind() != io::ErrorKind::Interrupted
        {
            eprintln!("Restarting the terminal service, but windows could not be checked: {error}");
        }
        let recorded = record_handoff_failure(
            state,
            job,
            result,
            handoff,
            &survivors.recovery_report(),
            &survivors.prepared_report(),
        );
        drop(handoff.take());
        survivors.release_recovery_reservation();
        if let Err(error) = settled
            && error.kind() == io::ErrorKind::Interrupted
        {
            if let Err(record_error) = recorded {
                eprintln!("Could not record the update failure: {record_error}");
            }
            return report_recovery_failure(state, job, invalid(error.to_string()));
        }
        let cli = installation.prefix.join("current/bin/cagents");
        #[cfg(target_os = "linux")]
        let starting_candidate =
            installed::selected_candidate(&installation.prefix, &target).is_ok();
        #[cfg(target_os = "linux")]
        let cli = if starting_candidate {
            target.join("bin/cagents")
        } else {
            cli
        };
        let mut command = Command::new(&cli);
        command.args(["daemon", "start"]);
        crate::install_guard::sanitize_child_environment(&mut command);
        #[cfg(target_os = "linux")]
        if starting_candidate && supports_workspace_candidate(&cli) {
            command.env(
                crate::install_guard::INSTALL_CANDIDATE_DAEMON_ENV,
                target.join("bin/cagentsd"),
            );
        }
        unsafe { command.pre_exec(crate::daemon::seal_inherited_descriptors) };
        guard.inherit_for_install(&mut command)?;
        let started = crate::install_guard::wait_daemon_start(
            &mut command,
            crate::install_guard::daemon_start_timeout()?,
        );
        verified = probe_recovery(census, &target, state, &job.id, &mut recording_errors)?;
        #[cfg(target_os = "linux")]
        survivors.observe_restored_work(&verified);
        recording_errors.extend(recorded.err().map(|e| e.to_string()));
        recording_errors.extend(verified.save(&outcome_path).err().map(|e| e.to_string()));
        if !verified.usable() {
            return report_recovery_failure(state, job, verified.failure());
        }
        if let Err(error) = started {
            return report_recovery_failure(
                state,
                job,
                invalid(format!(
                    "The daemon is Ready and its original inventory was verified, but its startup command reported failure: {error}. Run `cagents --no-start daemon status` and inspect the update log before retrying.",
                    error = error.error,
                )),
            );
        }
        require_successor(job, result, survivors, &verified);
        job.message.push_str(
            " The terminal service is ready and its original terminal inventory was verified.",
        );
        recording_errors.extend(write_job(state, job).err().map(|e| e.to_string()));
        finish_recording_recovery(&verified, recording_errors)
    } else {
        if let Err(error) = verified.save(&outcome_path) {
            eprintln!("Could not save recovery proof: {error}");
        }
        report_recovery_failure(state, job, verified.failure())
    }
}

/// Whether the daemon serving after a successful install failed to prove it
/// is the successor this update selected. That is an install failure, as it
/// was when the installer checked it: `result` becomes that failure and the
/// job records it, and the caller still reopens windows from `current`, the
/// build matched to the serving daemon. Returning early instead would leave
/// them to the update guard, which reopens this worker's own, older build.
fn require_successor(
    job: &mut UpdateJob,
    result: &mut Result<(), UpdateError>,
    survivors: &mut floor::Survivors,
    verified: &recovery::Receipt,
) -> bool {
    if result.is_err() {
        return false;
    }
    let Err(error) = survivors.verify_successor(verified) else {
        return false;
    };
    // Lead the log with the cause, as for any other install failure.
    eprintln!("{error}");
    record_primary_failure(
        job,
        &error,
        &survivors.recovery_report(),
        &survivors.prepared_report(),
    );
    *result = Err(error);
    true
}

fn probe_recovery(
    census: &recovery::Census,
    target: &Path,
    state: &Path,
    job_id: &str,
    errors: &mut Vec<String>,
) -> Result<recovery::Receipt, UpdateError> {
    match census.verify_with_target(target, state, job_id) {
        Ok(receipt) => Ok(receipt),
        Err(error) => {
            errors.push(error.to_string());
            #[cfg(target_os = "linux")]
            if let Ok(receipt) = census.verify_with_target_transient(target) {
                return Ok(receipt);
            }
            census.unobserved(&error)
        }
    }
}

fn finish_recording_recovery(
    verified: &recovery::Receipt,
    errors: Vec<String>,
) -> Result<Handoff, UpdateError> {
    if errors.is_empty() {
        Ok(Handoff::Served)
    } else if let recovery::Outcome::Usable { serving, .. } = &verified.outcome {
        Err(UpdateError::RecoveryUnrecorded {
            serving: Box::new(serving.clone()),
            detail: errors.join("; "),
        })
    } else {
        Err(invalid(format!(
            "{} Could not record recovery: {}",
            verified.failure(),
            errors.join("; ")
        )))
    }
}

fn recording_error_before_reopen(
    recovered: Result<Handoff, UpdateError>,
) -> Result<Option<UpdateError>, UpdateError> {
    match recovered {
        Ok(_) => Ok(None),
        Err(error @ UpdateError::RecoveryUnrecorded { .. }) => Ok(Some(error)),
        Err(error) => Err(error),
    }
}

fn report_recovery_failure<T>(
    state: &Path,
    job: &mut UpdateJob,
    error: UpdateError,
) -> Result<T, UpdateError> {
    job.phase = UpdatePhase::Failed;
    job.confirmation = None;
    if !job.message.is_empty() {
        job.message.push(' ');
    }
    job.message.push_str(&error.to_string());
    if let Err(record_error) = write_job(state, job) {
        eprintln!("Could not record update failure: {record_error}. {error}");
    }
    Err(error)
}

fn preflight_recovery_shell(shell: &Path) -> Result<(), UpdateError> {
    let mut command = Command::new(shell);
    crate::install_guard::sanitize_child_environment(&mut command);
    command
        .args([
            "--noprofile",
            "--norc",
            "-p",
            "-c",
            "[[ -n $BASH_VERSION ]] || exit 1; exec 189</dev/null 193</dev/null 194</dev/null 195</dev/null 196</dev/null; exec 189<&- 193<&- 194<&- 195<&- 196<&-",
        ])
        .env_remove("BASH_ENV")
        .env_remove("ENV")
        .stdin(Stdio::null());
    unsafe { command.pre_exec(crate::daemon::seal_inherited_descriptors) };
    bounded_command(
        &mut command,
        "Checking the recovery installer shell",
        4096,
        Duration::from_secs(5),
        &CancellationToken::new(),
    )
    .map(|_| ())
    .map_err(|error| {
        invalid(format!(
            "The update needs /bin/bash to preserve recovery ownership: {error}. The source daemon and panes are still running; nothing was changed in the installation"
        ))
    })
}

#[cfg(target_os = "linux")]
fn supports_workspace_candidate(cli: &Path) -> bool {
    let mut probe = Command::new(cli);
    probe.args(["daemon", "start", "--help"]);
    crate::install_guard::sanitize_child_environment(&mut probe);
    // SAFETY: the probe takes no authority from this worker.
    unsafe { probe.pre_exec(crate::daemon::seal_inherited_descriptors) };
    let help = bounded_command(
        &mut probe,
        "Checking managed daemon startup support",
        SMALL_ASSET_LIMIT,
        Duration::from_secs(5),
        &CancellationToken::new(),
    )
    .and_then(|mut output| {
        let mut help = String::new();
        output.read_to_string(&mut help)?;
        Ok(help)
    });
    match help {
        Ok(help) => help
            .lines()
            .any(|line| line.trim() == crate::install_guard::INSTALL_CANDIDATE_DAEMON_HELP),
        Err(error) => {
            eprintln!(
                "Starting without the optional workspace marker because the capability check failed. {error}"
            );
            false
        }
    }
}

fn preflight_candidate_preparation(installer: &File) -> Result<(), UpdateError> {
    let fd = installer.as_raw_fd();
    let mut command = Command::new("/bin/bash");
    crate::install_guard::sanitize_child_environment(&mut command);
    command
        .args(["--noprofile", "--norc", "-p"])
        .arg(format!("/proc/self/fd/{fd}"))
        .arg("--supports-prepared-candidate")
        .env_remove("BASH_ENV")
        .env_remove("ENV")
        .stdin(Stdio::null());
    unsafe { command.pre_exec(crate::daemon::seal_inherited_descriptors) };
    candidate::inherit(&mut command, fd);
    bounded_command(
        &mut command, "Checking retained candidate support", 4096,
        Duration::from_secs(10), &CancellationToken::new(),
    ).map(|_| ()).map_err(|error| invalid(format!(
        "This release installer cannot retain a recovery target before shutdown: {error}. The source daemon and panes are still running; choose a release with prepared-candidate support"
    )))
}

#[allow(clippy::too_many_arguments)]
fn run_installer(
    installation: &Installation,
    release: &Release,
    installer: &File,
    archive: &File,
    checksums: &File,
    restart_daemon: bool,
    guard: &crate::instance::UiUpdateGuard,
    handoff: Option<&crate::daemon::lease_handoff::LeaseHandoff>,
    job_id: &str,
    survivors: &floor::Survivors,
    prepare_candidate: bool,
    use_prepared_candidate: bool,
) -> Result<(), UpdateError> {
    // Keep sources above the destinations so remapping cannot overwrite a
    // still-needed input, even in a worker with many open descriptors.
    let files: Vec<File> = [installer, archive, checksums]
        .into_iter()
        .map(|file| {
            let fd = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 200) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(unsafe { File::from_raw_fd(fd) })
        })
        .collect::<io::Result<_>>()?;
    let inherited_files = [190, 191, 192];
    let mut command = Command::new(if restart_daemon {
        "/bin/bash"
    } else {
        "/bin/sh"
    });
    if restart_daemon {
        command.args(["--noprofile", "--norc", "-p"]);
    }
    command
        .arg(format!("/proc/self/fd/{}", inherited_files[0]))
        .args(["--version", &release.version, "--prefix"])
        .arg(&installation.prefix)
        .env(
            "CAGENTS_ARCHIVE",
            format!("/proc/self/fd/{}", inherited_files[1]),
        )
        .env(
            "CAGENTS_CHECKSUMS",
            format!("/proc/self/fd/{}", inherited_files[2]),
        )
        .env("CAGENTS_REPOSITORY", REPOSITORY)
        .env(
            recovery::CENSUS_ENV,
            recovery::census_path(&installation.prefix.join(".update"), job_id),
        )
        .env(
            recovery::OUTCOME_ENV,
            recovery::outcome_path(&installation.prefix.join(".update"), job_id),
        )
        .env(
            "CAGENTS_INSTALL_OWNER_CLI",
            installation
                .prefix
                .join("versions")
                .join(&installation.version)
                .join("bin/cagents"),
        )
        .env_remove("CAGENTS_INSTALL_RESULT_FD")
        .env_remove("ENV")
        .env_remove("BASH_ENV")
        .stdin(Stdio::null());
    if prepare_candidate {
        command.args(["--prepare-candidate", job_id]);
    } else {
        if use_prepared_candidate {
            command.args(["--prepared-candidate", job_id]);
        }
        if restart_daemon {
            command.arg("--restart-daemon");
        }
    }
    unsafe { command.pre_exec(crate::daemon::seal_inherited_descriptors) };
    guard.inherit_for_install(&mut command)?;
    // SAFETY: descriptor flags only; sealed anonymous files cannot be replaced
    // between checksum verification and the installer's own second verification.
    unsafe {
        command.pre_exec(move || {
            for (fd, target) in files.iter().zip(inherited_files) {
                if libc::dup2(fd.as_raw_fd(), target) == -1
                    || libc::fcntl(target, libc::F_SETFD, 0) == -1
                {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    if let Some(handoff) = handoff {
        handoff.inherit_for_installer(&mut command)?;
    }
    survivors.inherit_recovery(&mut command)?;
    // Do not kill an installer mid-transaction. Its migration protocol owns
    // bounded shutdown/startup and rollback, and its log survives every UI.
    let result = command.status()?;
    if result.success() {
        Ok(())
    } else {
        Err(invalid(format!(
            "installer failed ({result}); inspect the update log before retrying"
        )))
    }
}

fn set_phase(
    state: &Path,
    job: &mut UpdateJob,
    phase: UpdatePhase,
    message: &str,
) -> Result<(), UpdateError> {
    job.phase = phase;
    job.message = message.into();
    write_job(state, job)
}

fn private_create(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
}
fn read_private(path: &Path, limit: u64) -> Result<Vec<u8>, UpdateError> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
        || metadata.len() > limit
    {
        return Err(invalid("unsafe updater state file"));
    }
    let mut bytes = Vec::new();
    (&mut file).take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(invalid("updater state exceeds limit"));
    }
    Ok(bytes)
}
fn read_job(state: &Path) -> Result<Option<UpdateJob>, UpdateError> {
    match read_private(&state.join("status.json"), JOB_STATE_LIMIT) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(UpdateError::Io(error)) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn write_job(state: &Path, job: &UpdateJob) -> Result<(), UpdateError> {
    write_state_file(state, "status.json", job)
}

/// With the worker lease held, publish the replacement before retiring the
/// optional details for the previous job.
fn write_new_job(state: &Path, job: &UpdateJob) -> Result<(), UpdateError> {
    write_job(state, job)?;
    if let Err(error) = resume_census::clear(state) {
        tracing::warn!(%error, "could not clear superseded update resume data");
    }
    Ok(())
}

fn write_state_file(state: &Path, name: &str, value: &impl Serialize) -> Result<(), UpdateError> {
    let temporary = state.join(format!("status-{}.tmp", uuid::Uuid::new_v4()));
    write_state_file_through(state, name, &temporary, value)
}

fn write_state_file_through(
    state: &Path,
    name: &str,
    temporary: &Path,
    value: &impl Serialize,
) -> Result<(), UpdateError> {
    let mut file = private_create(temporary)?;
    let result = (|| {
        serde_json::to_writer(&mut file, value)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        fs::rename(temporary, state.join(name))?;
        File::open(state)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}
fn acquire_lock(state: &Path) -> Result<crate::instance::OwnedLock, UpdateError> {
    lock_file(open_worker_lock(state)?)
}

fn open_worker_lock(state: &Path) -> Result<File, UpdateError> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(state.join("lock"))?;
    validate_lock(&file)?;
    Ok(file)
}

fn lock_file(file: File) -> Result<crate::instance::OwnedLock, UpdateError> {
    crate::instance::owned_file_lock(file, libc::LOCK_EX | libc::LOCK_NB).map_err(|error| {
        if error.kind() == io::ErrorKind::WouldBlock {
            UpdateError::Busy
        } else {
            error.into()
        }
    })
}

fn validate_lock(file: &File) -> Result<(), UpdateError> {
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
        || metadata.nlink() != 1
    {
        return Err(invalid("unsafe updater lock"));
    }
    Ok(())
}
fn inherited_lock(state: &Path) -> Result<File, UpdateError> {
    // SAFETY: F_GETFD probes existence before taking ownership of the reserved fd.
    if unsafe { libc::fcntl(WORKER_LOCK_FD, libc::F_GETFD) } == -1 {
        return Err(invalid(
            "update-worker must be started by the Update action",
        ));
    }
    let file = unsafe { File::from_raw_fd(WORKER_LOCK_FD) };
    validate_lock(&file)?;
    let actual = file.metadata()?;
    let expected = fs::symlink_metadata(state.join("lock"))?;
    if actual.dev() != expected.dev() || actual.ino() != expected.ino() {
        return Err(invalid("worker inherited the wrong lock"));
    }
    let lock = lock_file(file)?;
    if unsafe { libc::fcntl(lock.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
        return Err(io::Error::last_os_error().into());
    }
    // The successor may inherit this same description with the acknowledged
    // checkpoint. The worker must close its copy without issuing LOCK_UN.
    Ok(lock.into_file())
}

/// Stream a subprocess into sealed storage without buffering a release binary
/// in memory. Extraction and candidate probes share the downloader's limits.
fn bounded_command(
    command: &mut Command,
    operation: &'static str,
    limit: u64,
    timeout: Duration,
    cancellation: &CancellationToken,
) -> Result<File, UpdateError> {
    bounded_command_with_stderr(
        command,
        operation,
        limit,
        timeout,
        cancellation,
        Stdio::null(),
    )
}

fn bounded_command_with_stderr(
    command: &mut Command,
    operation: &'static str,
    limit: u64,
    timeout: Duration,
    cancellation: &CancellationToken,
    stderr: Stdio,
) -> Result<File, UpdateError> {
    if cancellation.cancelled() {
        return Err(UpdateError::Cancelled);
    }
    let mut file = anonymous_file()?;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(stderr)
        .process_group(0);
    let child = command
        .spawn()
        .map_err(|error| invalid(format!("cannot start {operation}: {error}")))?;
    let mut child = StreamingChild::new(child)?;
    let mut pipe = child.child.stdout.take().expect("piped stdout");
    let result = (|| {
        let fd = pipe.as_raw_fd();
        // SAFETY: flags are changed on the live stdout descriptor only.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags == -1 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1
        {
            return Err(io::Error::last_os_error().into());
        }
        let start = Instant::now();
        let mut total = 0u64;
        let mut buffer = [0u8; 64 * 1024];
        loop {
            if cancellation.cancelled() {
                return Err(UpdateError::Cancelled);
            }
            if start.elapsed() > timeout {
                return Err(UpdateError::Timeout(operation));
            }
            match pipe.read(&mut buffer) {
                Ok(0) => (),
                Ok(length) => {
                    total += length as u64;
                    if total > limit {
                        return Err(invalid(format!("{operation} exceeds its size limit")));
                    }
                    file.write_all(&buffer[..length])?;
                    continue;
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    let mut watched = libc::pollfd {
                        fd,
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    // SAFETY: the pipe owns fd and watched holds one pollfd.
                    // Recheck cancellation and the deadline after a bounded wait.
                    if unsafe { libc::poll(&mut watched, 1, 20) } < 0 {
                        let error = io::Error::last_os_error();
                        if error.kind() != io::ErrorKind::Interrupted {
                            return Err(error.into());
                        }
                    }
                    continue;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.into()),
            }
            if let Some(status) = child.observed_exit_status()? {
                if !status.success() {
                    return Err(UpdateError::Exited { operation, status });
                }
                break;
            }
            // Stdout reached EOF, but the child may still be running. A
            // readability wait on a hung-up pipe would wake immediately.
            thread::sleep(Duration::from_millis(20));
        }
        let mut file = seal_file(file)?;
        file.seek(SeekFrom::Start(0))?;
        Ok(file)
    })();
    // Keep the original leader unreaped through failed status and sealing/seek
    // errors, since each still needs original-group cleanup. Success preserves
    // the existing policy of leaving independently running descendants alone.
    let cleanup = child.finish(result.is_err());
    match (result, cleanup) {
        (Err(operation), Err(cleanup)) => Err(UpdateError::Cleanup {
            operation: Box::new(operation),
            cleanup,
        }),
        (Err(operation), Ok(())) => Err(operation),
        (Ok(_), Err(cleanup)) => Err(cleanup.into()),
        (Ok(file), Ok(())) => Ok(file),
    }
}

/// Sole owner of the streaming command. No observation releases its leader
/// until every operation that can still fail and require group cleanup ends.
struct StreamingChild {
    child: std::process::Child,
    identity: OwnedFd,
    finished: bool,
}

impl StreamingChild {
    fn new(child: std::process::Child) -> io::Result<Self> {
        // Capture before the freshly spawned child can be reaped or handed off.
        let identity = crate::process::identity::child_identity(&child);
        Self::with_identity(child, identity)
    }

    fn with_identity(
        mut child: std::process::Child,
        identity: io::Result<OwnedFd>,
    ) -> io::Result<Self> {
        let identity = match identity {
            Ok(identity) => identity,
            Err(error) => {
                // Capture failed before any reaping/handoff. The fresh leader
                // still reserves its original group; no lifecycle fallback follows.
                let group = if unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) } == 0 {
                    Ok(())
                } else {
                    let error = io::Error::last_os_error();
                    if error.raw_os_error() == Some(libc::ESRCH) {
                        Ok(())
                    } else {
                        Err(error)
                    }
                };
                // Never synchronously wait on a known-live, signal-denied child.
                let cleanup = child
                    .kill()
                    .and_then(|()| child.wait().map(|_| ()))
                    .and(group);
                return Err(match cleanup {
                    Ok(()) => error,
                    Err(cleanup) => io::Error::new(
                        error.kind(),
                        format!("{error}; streaming startup cleanup is unconfirmed: {cleanup}"),
                    ),
                });
            }
        };
        Ok(Self {
            child,
            identity,
            finished: false,
        })
    }

    /// Only finish omits WNOWAIT, after its last possible group signal.
    fn status(&self, flags: i32) -> io::Result<Option<std::process::ExitStatus>> {
        crate::process::identity::child_exit_status(&self.identity, self.child.id(), flags)
    }

    fn observed_exit_status(&self) -> io::Result<Option<std::process::ExitStatus>> {
        self.status(libc::WEXITED | libc::WNOHANG | libc::WNOWAIT)
    }

    fn finish(&mut self, terminate_group: bool) -> io::Result<()> {
        self.finish_with(terminate_group, |group| {
            // SAFETY: the sole owner retains its original leader until final reap.
            if unsafe { libc::kill(-(group as i32), libc::SIGKILL) } == 0 {
                Ok(())
            } else {
                let error = io::Error::last_os_error();
                if error.raw_os_error() == Some(libc::ESRCH) {
                    Ok(())
                } else {
                    Err(error)
                }
            }
        })
    }

    fn finish_with(
        &mut self,
        terminate_group: bool,
        signal: impl FnOnce(u32) -> io::Result<()>,
    ) -> io::Result<()> {
        if self.finished {
            return Ok(());
        }
        // Ownership loss is final; Drop cannot retry a numeric signal later.
        self.finished = true;
        let observed = self.observed_exit_status()?;
        let cleanup = if terminate_group {
            signal(self.child.id())
        } else {
            Ok(())
        };
        // Darwin refuses to signal a group whose only member is an exited
        // leader awaiting its reap, as this one is: nothing is left to kill.
        #[cfg(target_os = "macos")]
        let cleanup = match cleanup {
            Err(error) if observed.is_some() && error.raw_os_error() == Some(libc::EPERM) => Ok(()),
            cleanup => cleanup,
        };
        // A failed signal must not leave a known-exited original leader as a
        // zombie. Conversely, a known-live signal-denied child cannot be waited
        // on indefinitely just to report cleanup uncertainty.
        if cleanup.is_ok() || observed.is_some() {
            let reap = self.status(libc::WEXITED).and_then(|status| {
                status.ok_or_else(|| {
                    io::Error::other("streaming child final reap returned no status")
                })
            });
            if let Err(reap) = reap {
                return Err(match cleanup {
                    Err(cleanup) => io::Error::new(
                        cleanup.kind(),
                        format!("{cleanup}; final reap also failed: {reap}"),
                    ),
                    Ok(()) => reap,
                });
            }
        }
        cleanup
    }
}

impl Drop for StreamingChild {
    fn drop(&mut self) {
        let _ = self.finish(true);
    }
}

#[cfg(target_os = "linux")]
fn anonymous_file() -> io::Result<File> {
    let name = std::ffi::CString::new("cagents-verified-update").expect("literal has no nul");
    let fd =
        unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING) };
    if fd == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}
/// Darwin has no memfd: an unlinked file in the per-user temporary
/// directory, which no other process can name. Its descriptor closes on exec.
#[cfg(target_os = "macos")]
fn anonymous_file() -> io::Result<File> {
    tempfile::tempfile()
}
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn anonymous_file() -> io::Result<File> {
    Err(io::Error::other("self-update requires Linux or macOS"))
}
/// The file `anonymous_file` made, its bytes fixed from here on: every later
/// write, truncation or resize through the returned file fails.
#[cfg(target_os = "linux")]
fn seal_file(file: File) -> io::Result<File> {
    let seals = libc::F_SEAL_WRITE | libc::F_SEAL_GROW | libc::F_SEAL_SHRINK | libc::F_SEAL_SEAL;
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_ADD_SEALS, seals) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(file)
}
/// Darwin has no seals, and no file flag refuses writes through a descriptor
/// already open for them. Sealing instead returns a read-only descriptor of
/// a clone of the bytes written so far, so every later write or truncation
/// through it fails, as on a sealed memfd. On APFS the clone shares the
/// file's blocks; elsewhere the bytes are copied. The clone is unlinked at
/// once and lives only as long as the returned file.
#[cfg(target_os = "macos")]
fn seal_file(file: File) -> io::Result<File> {
    use std::os::unix::fs::FileExt;
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("sealed");
    let parent = File::open(directory.path())?;
    // SAFETY: both descriptors are open for the call and the name is
    // NUL-terminated. The clone is created anew, never followed.
    let cloned =
        unsafe { libc::fclonefileat(file.as_raw_fd(), parent.as_raw_fd(), c"sealed".as_ptr(), 0) };
    if cloned == -1 {
        let error = io::Error::last_os_error();
        if !matches!(
            error.raw_os_error(),
            Some(libc::ENOTSUP | libc::EOPNOTSUPP | libc::EXDEV)
        ) {
            return Err(error);
        }
        let mut copy = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_CLOEXEC)
            .open(&path)?;
        let mut buffer = vec![0_u8; 1 << 20];
        let mut offset = 0;
        loop {
            match file.read_at(&mut buffer, offset) {
                Ok(0) => break,
                Ok(read) => {
                    copy.write_all(&buffer[..read])?;
                    offset += read as u64;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    }
    // Opened close-on-exec, as the writable file was.
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_CLOEXEC)
        .open(&path)
}
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn seal_file(_: File) -> io::Result<File> {
    Err(io::Error::other("self-update requires Linux or macOS"))
}

fn checksum_for(manifest: &str, name: &str) -> Result<[u8; 32], UpdateError> {
    let mut found = None;
    for line in manifest.lines() {
        let bytes = line.as_bytes();
        if bytes.len() < 67 || bytes[64] != b' ' || !matches!(bytes[65], b' ' | b'*') {
            return Err(invalid("malformed release checksum manifest"));
        }
        if &line[66..] != name {
            continue;
        }
        if found.is_some() {
            return Err(invalid(format!("duplicate checksum for {name}")));
        }
        let mut digest = [0u8; 32];
        for (index, pair) in bytes[..64].chunks_exact(2).enumerate() {
            let high = (pair[0] as char)
                .to_digit(16)
                .ok_or_else(|| invalid("invalid SHA-256 digest"))?;
            let low = (pair[1] as char)
                .to_digit(16)
                .ok_or_else(|| invalid("invalid SHA-256 digest"))?;
            digest[index] = ((high << 4) | low) as u8;
        }
        found = Some(digest);
    }
    found.ok_or_else(|| invalid(format!("release lacks checksum for {name}")))
}
fn verify_digest(file: &mut File, expected: &[u8; 32]) -> Result<(), UpdateError> {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    use sha2_image::{Digest, Sha256};
    file.seek(SeekFrom::Start(0))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let length = file.read(&mut buffer)?;
        if length == 0 {
            break;
        }
        hasher.update(&buffer[..length]);
    }
    if &hasher.finalize()[..] != expected {
        return Err(invalid(
            "release SHA-256 verification failed; installation was not changed",
        ));
    }
    file.seek(SeekFrom::Start(0))?;
    Ok(())
}

#[cfg(test)]
mod tests;

/// A failure an older worker recorded against the build a window runs.
#[cfg(test)]
mod reconciliation_tests;
