//! `cagents device update`: bring a saved device to the build this computer
//! runs, so its windows and commands can reach the device's daemon again.
//!
//! The window and the daemon must speak the same protocol. Linux receives
//! the desktop's installed build over SSH. Apple Silicon uses its own
//! verified, matching release and runs its installed updater over SSH.
//! Both routes use the device's update review. See docs/devices.md#updating-a-device.

use std::{
    fs,
    io::{self, BufRead, IsTerminal, Read, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc::RecvTimeoutError},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{
    DEFAULT_EXECUTABLE, Device, FIND_REMOTE_CLI, control_path, quote, remote_executable, ssh,
};
use crate::{
    control::{ControlClient, ControlError},
    terminal_ipc::PROTOCOL_VERSION,
    update::{LinuxInstaller, UpdateError, UpdateJob, UpdatePhase},
};

/// The installer of this very build, which knows its own archive layout.
const INSTALLER: &str = include_str!("../../install.sh");
/// The installer's marker on a tree staged by `--stage-for-upgrade`, holding
/// the version it was staged beside.
const STAGED_MARKER: &str = ".cagents-local-candidate-v1";
const TARGET: &str = "x86_64-unknown-linux-gnu";
const LINUX_BUILD: bool = cfg!(all(
    target_os = "linux",
    target_arch = "x86_64",
    target_env = "gnu"
));
/// zlib level for the archive. Level 1 compresses this tree at several
/// hundred MB/s to within a few percent of level 6, which needs seconds more
/// than it saves on a local network.
const COMPRESSION: u32 = 1;

#[derive(Clone, Copy, Debug, Default)]
pub struct Options {
    /// Accept the device's update review without a prompt.
    pub yes: bool,
    /// Wait for active native turns on the device to finish rather than
    /// interrupting them to resume after the update.
    pub wait_for_idle: bool,
}

/// The first release whose `daemon upgrade` takes `--wait-for-idle`.
const WAIT_FOR_IDLE_SINCE: semver::Version = semver::Version::new(0, 2, 7);

/// Whether the device's installed CLI takes `--wait-for-idle`.
fn remote_waits_for_idle(remote: &Remote) -> bool {
    remote
        .installation
        .as_ref()
        .and_then(|found| found.current.as_deref())
        .and_then(|current| semver::Version::parse(current).ok())
        .is_some_and(|current| current >= WAIT_FOR_IDLE_SINCE)
}

/// The device's own cagents, which drives its update, can't be asked to let
/// its chats finish first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CannotWait {
    pub device: String,
}

impl std::fmt::Display for CannotWait {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let device = &self.device;
        write!(
            f,
            "{device}'s installed cagents cannot be asked to wait for its conversations from here. Update it without --wait-for-idle to interrupt and resume their turns, or update from the cagents app on {device}."
        )
    }
}

impl std::error::Error for CannotWait {}

/// What `update` did.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The device's daemon already speaks this computer's protocol and is no
    /// older a release, or it is stopped and its CLI would start such a one
    /// (`running` is false).
    AlreadyCompatible { running: bool },
    /// The device now runs this computer's build. `sent` is the archive's
    /// size when it had to be uploaded.
    Updated { sent: Option<u64>, version: String },
    /// The device had no cagents; it now has this computer's build, and its
    /// daemon starts with the first connection.
    Installed { sent: u64 },
    /// It was cancelled before the device's daemon was handed over.
    Cancelled(Cancelled),
}

/// What an update that was cancelled leaves on the device.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Cancelled {
    /// The build had begun to be unpacked beside the version in use, which
    /// stays in use.
    pub unpacked: bool,
    /// The temporary folder, when it couldn't be confirmed as removed.
    pub left: Option<String>,
}

impl Cancelled {
    /// Says so of the device `name`.
    pub fn describe(&self, name: &str) -> String {
        match (self.unpacked, &self.left) {
            (false, None) => format!("Update cancelled. Nothing changed on {name}."),
            (true, None) => format!("Update cancelled. {name} still runs its old version."),
            (false, Some(left)) => {
                format!("Update cancelled. A temporary folder may be left on {name}: {left}")
            }
            (true, Some(left)) => format!(
                "Update cancelled. {name} still runs its old version. A temporary folder may be left there: {left}"
            ),
        }
    }
}

/// Lets another thread cancel an update until it is committed: until the
/// device's daemon is handed over, or a first install is unpacked. Whichever
/// of the two comes first holds, and the other is told.
#[derive(Default)]
pub struct Control(Mutex<Progress>);

#[derive(Default)]
struct Progress {
    decision: Decision,
    unpacking: Unpacking,
    /// The SSH command a cancellation ends. A write to a stalled link would
    /// otherwise hold the update until SSH gives up on it.
    command: Option<Arc<Mutex<Child>>>,
    left: Option<String>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Decision {
    #[default]
    Open,
    Cancelled,
    Committed,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Unpacking {
    #[default]
    NotStarted,
    UnderWay,
    Over,
}

/// What asking to cancel an update did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cancelling {
    Stopping,
    /// The device's installer isn't cut off partway.
    OnceUnpacked,
    /// The update is committed, and goes on.
    TooLate,
}

impl Control {
    fn progress(&self) -> MutexGuard<'_, Progress> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn cancel(&self) -> Cancelling {
        let mut progress = self.progress();
        if progress.decision == Decision::Committed {
            return Cancelling::TooLate;
        }
        progress.decision = Decision::Cancelled;
        if let Some(command) = &progress.command {
            let _ = lock(command).kill();
        }
        if progress.unpacking == Unpacking::UnderWay {
            Cancelling::OnceUnpacked
        } else {
            Cancelling::Stopping
        }
    }

    /// Puts the update beyond cancelling, unless it was cancelled.
    fn commit(&self) -> io::Result<()> {
        let mut progress = self.progress();
        progress.check()?;
        progress.decision = Decision::Committed;
        Ok(())
    }

    fn check(&self) -> io::Result<()> {
        self.progress().check()
    }

    /// Has a cancellation end `command`, until the returned guard is dropped.
    fn ends(&self, command: &Arc<Mutex<Child>>) -> Ends<'_> {
        let mut progress = self.progress();
        if progress.decision == Decision::Cancelled {
            let _ = lock(command).kill();
        }
        progress.command = Some(command.clone());
        Ends(self)
    }

    fn start_unpacking(&self) -> io::Result<()> {
        let mut progress = self.progress();
        progress.check()?;
        progress.unpacking = Unpacking::UnderWay;
        Ok(())
    }

    fn unpacked(&self) {
        self.progress().unpacking = Unpacking::Over;
    }

    fn cancelled(&self) -> Option<Cancelled> {
        let progress = self.progress();
        (progress.decision == Decision::Cancelled).then(|| Cancelled {
            unpacked: progress.unpacking != Unpacking::NotStarted,
            left: progress.left.clone(),
        })
    }
}

impl Progress {
    fn check(&self) -> io::Result<()> {
        if self.decision == Decision::Cancelled {
            // Not `Interrupted`, which `write_all` takes as a reason to retry.
            return Err(io::Error::other("The update was cancelled."));
        }
        Ok(())
    }
}

struct Ends<'a>(&'a Control);

impl Drop for Ends<'_> {
    fn drop(&mut self) {
        self.0.progress().command = None;
    }
}

fn lock(command: &Mutex<Child>) -> MutexGuard<'_, Child> {
    command.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Progress, for a person waiting on a transfer that can take a minute.
#[derive(Debug)]
pub enum Step<'a> {
    Inspecting,
    Sending {
        read: u64,
        total: u64,
    },
    Installing,
    /// The update can't be cancelled from here on.
    Committed,
    Upgrading,
    /// The link was lost after the handover, and the device is looked for.
    LinkLost,
    /// The device's own update, which nothing here drives, is still under way.
    Following,
    /// The same, while it waits, as it says, for its chats to finish.
    Waiting(&'a str),
    Verifying,
    /// A note the person should act on, such as a PATH that lacks cagents.
    Note(&'a str),
}

/// An update whose end isn't known here. The device runs it by itself from the
/// handover on, so [`follow`] can still tell how it ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unsettled {
    pub device: String,
    /// The device can't be asked. Otherwise it said that it is still updating.
    pub lost: bool,
    /// The update the device had on record before the one to follow, so that
    /// how an earlier one ended isn't taken for the end of this one.
    pub before: Option<String>,
}

impl std::fmt::Display for Unsettled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let device = &self.device;
        if self.lost {
            write!(
                f,
                "Lost the connection to {device}, so it isn’t known whether the update finished. It may still be updating."
            )
        } else {
            write!(f, "{device} is already being updated.")
        }
    }
}

impl std::error::Error for Unsettled {}

impl From<Unsettled> for io::Error {
    fn from(unsettled: Unsettled) -> Self {
        Self::other(unsettled)
    }
}

/// The latest update on a device's record, as its `daemon latest-update` says
/// it to the computer that asks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LatestUpdate {
    id: String,
    version: String,
    phase: UpdatePhase,
    message: String,
}

impl From<UpdateJob> for LatestUpdate {
    fn from(job: UpdateJob) -> Self {
        Self {
            id: job.id,
            version: job.version,
            phase: job.phase,
            message: job.message,
        }
    }
}

impl std::fmt::Display for LatestUpdate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "cagents {}: {}", self.version, self.message)
    }
}

/// The device's daemon, as seen through its bridge without starting it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Daemon<Build> {
    Compatible(Build),
    Speaks(u16),
    Stopped,
    /// It could not be reached for another reason; the device's own update
    /// review knows its daemon better than this computer does.
    Unknown(String),
}

/// Why this computer can't install or update cagents on a device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Blocked {
    pub reason: String,
    /// What to run on the device instead. It is this computer's own, never
    /// anything the device said, so it can be offered to be copied.
    pub command: Option<String>,
}

impl std::fmt::Display for Blocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)?;
        match &self.command {
            Some(command) => write!(f, "\n\n{command}"),
            None => Ok(()),
        }
    }
}

impl std::error::Error for Blocked {}

impl From<&io::Error> for Blocked {
    fn from(error: &io::Error) -> Self {
        error
            .get_ref()
            .and_then(|error| error.downcast_ref::<Self>())
            .cloned()
            .unwrap_or_else(|| Self {
                reason: error.to_string(),
                command: None,
            })
    }
}

/// What [`update`] would do, found the same way and without changing the
/// device.
#[derive(Debug, PartialEq, Eq)]
pub enum Check {
    Compatible,
    /// It can be used as it is, but runs this older release, which an update
    /// from here replaces unless `blocked` says why it can't.
    Older {
        version: String,
        blocked: Option<Blocked>,
    },
    /// It has an older cagents; its daemon, if it answered, speaks `protocol`.
    /// An update from here replaces it unless `blocked` says what to run there
    /// instead.
    Update {
        protocol: Option<u16>,
        blocked: Option<Blocked>,
    },
    /// Its live daemon must be stopped before updating.
    UpdateWhenStopped {
        protocol: u16,
    },
    /// It has no cagents. An update from here installs it unless `blocked`
    /// says why it can't.
    Install {
        blocked: Option<Blocked>,
    },
    /// It has a newer cagents, which is never replaced.
    Newer {
        protocol: u16,
    },
}

/// Like [`update`], `device` must be the selected device. Also returns the
/// note [`update`] would give, such as an executable SSH commands cannot find.
pub fn check(device: &Device) -> io::Result<(Check, Option<String>)> {
    let local = Local::current()?;
    let session = Session::open(device, Arc::default())?;
    let remote = Remote::probe(&session, device, &local.version)?;
    let daemon = daemon_state(super::existing_socket_path())?;
    if let Some(protocol) = newer(&remote, &daemon) {
        return Ok((Check::Newer { protocol }, None));
    }
    if let Daemon::Speaks(protocol) = daemon
        && super::requires_offline_update(protocol)
    {
        return Ok((Check::UpdateWhenStopped { protocol }, None));
    }
    let planned = plan(device, &local, &remote, &daemon).and_then(|plan| {
        verify_release(device, &local.version, &plan.action)?;
        Ok(plan)
    });
    if let Some(version) = usable_older(&local.version, &remote, &daemon) {
        return Ok(match planned {
            Ok(plan) if plan.action != Action::Nothing => (
                Check::Older {
                    version: version.to_owned(),
                    blocked: None,
                },
                plan.note,
            ),
            Ok(plan) => (Check::Compatible, plan.note),
            Err(error) => (
                Check::Older {
                    version: version.to_owned(),
                    blocked: Some(Blocked::from(&error)),
                },
                None,
            ),
        });
    }
    let protocol = match daemon {
        Daemon::Speaks(protocol) => Some(protocol),
        _ => remote.protocol,
    };
    if let Some(refused) =
        install_refused(&remote, &planned).or_else(|| update_refused(&remote, protocol, &planned))
    {
        return Ok((refused, None));
    }
    let plan = planned?;
    let check = match plan.action {
        Action::Nothing => Check::Compatible,
        Action::Install { upgrade: false, .. } => Check::Install { blocked: None },
        Action::Install { .. } | Action::Upgrade { .. } | Action::MacRelease { .. } => {
            Check::Update {
                protocol,
                blocked: None,
            }
        }
        Action::MacInstaller | Action::LinuxInstaller { .. } => {
            unreachable!("Installer requirement was reported by verification")
        }
    };
    Ok((check, plan.note))
}

/// What a device without cagents lacks when this computer can't install it
/// there, such as one of another architecture, or a Mac that needs its own
/// installer. It was inspected all the same, and the reason says what to do.
/// What only went wrong for now, such as reading the release, stays an error.
fn install_refused(remote: &Remote, planned: &io::Result<Plan>) -> Option<Check> {
    let error = planned.as_ref().err()?;
    if remote.resolved.is_some()
        || !remote.inspected()
        || error.kind() != io::ErrorKind::Unsupported
    {
        return None;
    }
    Some(Check::Install {
        blocked: Some(error.into()),
    })
}

/// What stands between an older device and an update from here, as on a Mac
/// that needs its own installer first, or on a full disk. One whose cagents
/// speaks this computer's protocol is called older only when there is a
/// command to run on it.
fn update_refused(
    remote: &Remote,
    protocol: Option<u16>,
    planned: &io::Result<Plan>,
) -> Option<Check> {
    let error = planned.as_ref().err()?;
    if remote.resolved.is_none() || error.kind() != io::ErrorKind::Unsupported {
        return None;
    }
    let blocked = Blocked::from(error);
    let older = protocol.is_none_or(|protocol| protocol < PROTOCOL_VERSION);
    (older || blocked.command.is_some()).then_some(Check::Update {
        protocol,
        blocked: Some(blocked),
    })
}

/// Brings `device` to the build this executable belongs to. `device` must be
/// the selected device ([`super::select`]). `control` can cancel it.
pub fn update(
    device: &Device,
    options: Options,
    control: &Arc<Control>,
    progress: &mut dyn FnMut(Step),
) -> io::Result<Outcome> {
    let result = update_unless_cancelled(device, options, control, progress);
    // Whatever it stopped on follows from the cancellation, which nothing
    // that was done can have come after.
    match control.cancelled() {
        Some(cancelled) => Ok(Outcome::Cancelled(cancelled)),
        None => result,
    }
}

fn update_unless_cancelled(
    device: &Device,
    options: Options,
    control: &Arc<Control>,
    progress: &mut dyn FnMut(Step),
) -> io::Result<Outcome> {
    let local = Local::current()?;
    progress(Step::Inspecting);
    let session = Session::open(device, control.clone())?;
    let remote = Remote::probe(&session, device, &local.version)?;
    let daemon = daemon_state(super::existing_socket_path())?;
    control.check()?;
    let plan = plan(device, &local, &remote, &daemon)?;
    let mac_release = verify_release(device, &local.version, &plan.action)?;
    if let Some(note) = &plan.note {
        progress(Step::Note(note));
    }
    let hands_over = matches!(
        plan.action,
        Action::Upgrade { .. } | Action::MacRelease { .. } | Action::Install { upgrade: true, .. }
    );
    // Refuse before sending anything when nobody can answer the review.
    if hands_over && !options.yes && !(io::stdin().is_terminal() && io::stderr().is_terminal()) {
        return Err(io::Error::other(format!(
            "{name}'s update needs a decision about its running work. Run `cagents device update {name}` in a terminal to review it, or pass --yes to accept it: terminals continue, other conversations have their current turn interrupted and resume after the update, and anything else that would stop blocks the update.",
            name = device.name
        )));
    }
    // A Mac's release update is driven by its own installed CLI, which can
    // be asked to wait only from the release that added the choice.
    if options.wait_for_idle
        && matches!(plan.action, Action::MacRelease { .. })
        && !remote_waits_for_idle(&remote)
    {
        return Err(io::Error::other(CannotWait {
            device: device.name.clone(),
        }));
    }
    // One already under way there would refuse this one, so say so before
    // sending a build for nothing.
    if hands_over
        && let Some(cli) = &remote.resolved
        && matches!(session.look(cli)?, Look::Updating(_))
    {
        return Err(already_updating(device, None).into());
    }
    let sent = match &plan.action {
        Action::Nothing => {
            return Ok(Outcome::AlreadyCompatible {
                running: matches!(daemon, Daemon::Compatible(_)),
            });
        }
        Action::Upgrade { .. } | Action::MacRelease { .. } => None,
        Action::MacInstaller | Action::LinuxInstaller { .. } => {
            unreachable!("Installer requirement was reported by verification")
        }
        Action::Install { prefix, upgrade } => {
            // A first install is in use as soon as it is unpacked.
            let selects = !upgrade;
            let sent = session.upload_and_stage(&local, prefix, selects, progress)?;
            Some(sent)
        }
    };
    let cli = match plan.action {
        Action::Install { upgrade: false, .. } => {
            progress(Step::Verifying);
            verify_selected_installation(
                device,
                &local.version,
                Remote::probe(&session, device, &local.version)?,
            )?;
            return Ok(Outcome::Installed {
                sent: sent.unwrap_or_default(),
            });
        }
        Action::Install { prefix, .. } => {
            format!("{prefix}/versions/{}/bin/cagents", local.version)
        }
        Action::Upgrade { cli } | Action::MacRelease { cli } => cli,
        Action::Nothing | Action::MacInstaller | Action::LinuxInstaller { .. } => {
            unreachable!("returned above")
        }
    };
    let release = mac_release
        .as_ref()
        .map(|(version, digest)| (version.as_str(), digest.as_str()));
    let version = release.map_or(local.version.as_str(), |(version, _)| version);
    session.hand_over(device, &cli, version, release, options, progress)?;
    progress(Step::Verifying);
    verify_update(
        device,
        version,
        daemon_build(super::existing_socket_path())?,
        || Remote::probe(&session, device, version),
    )?;
    Ok(Outcome::Updated {
        sent,
        version: version.to_owned(),
    })
}

/// Finds out how an update already under way on `device` ended, without
/// starting one: one whose link was lost, or that something else started.
/// `before` is [`Unsettled::before`]. Cancelling only stops looking.
pub fn follow(
    device: &Device,
    before: Option<String>,
    control: &Arc<Control>,
    progress: &mut dyn FnMut(Step),
) -> io::Result<Outcome> {
    let local = Local::current()?;
    progress(Step::Inspecting);
    let session = Session::open(device, control.clone())?;
    let Ok(remote) = Remote::probe(&session, device, &local.version) else {
        return Err(Unsettled {
            device: device.name.clone(),
            lost: true,
            before,
        }
        .into());
    };
    let (cli, version) = followed(&local.version, &remote).ok_or_else(|| {
        io::Error::other(format!(
            "{} has no cagents that says how its update ended.",
            device.name
        ))
    })?;
    let ended = session.settle(device, &cli, &version, before, progress)?;
    if ended != version {
        return Err(io::Error::other(format!(
            "{} finished updating to cagents {ended}, not this computer’s {version}.",
            device.name
        )));
    }
    progress(Step::Verifying);
    verify_update(
        device,
        &version,
        daemon_build(super::existing_socket_path())?,
        || Remote::probe(&session, device, &version),
    )?;
    Ok(Outcome::Updated {
        sent: None,
        version,
    })
}

/// The CLI on the device that can say how its update ended, and the version
/// an update from this computer brings it to. The build this computer sent
/// can be asked before it is the selected one.
fn followed(ours: &str, remote: &Remote) -> Option<(String, String)> {
    let installation = remote.installation.as_ref()?;
    let prefix = &installation.prefix;
    let cli = if installation.has_wanted {
        format!("{prefix}/versions/{ours}/bin/cagents")
    } else {
        format!("{prefix}/current/bin/cagents")
    };
    let version = if remote.os == "Darwin" {
        // A Mac takes the published release, which carries no build metadata.
        let mut version = semver::Version::parse(ours).ok()?;
        version.build = semver::BuildMetadata::EMPTY;
        version.to_string()
    } else {
        ours.to_owned()
    };
    Some((cli, version))
}

/// `before` is [`Unsettled::before`]. Without one, whatever the device has on
/// record by the time it is asked again is the update to follow.
fn already_updating(device: &Device, before: Option<String>) -> Unsettled {
    Unsettled {
        device: device.name.clone(),
        lost: false,
        before,
    }
}

/// What a device says of its latest update.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Look {
    NoUpdate,
    Updating(LatestUpdate),
    Ended(LatestUpdate),
    /// Its cagents predates the question, or couldn't answer it.
    Silent,
}

impl Look {
    /// Reads what `daemon latest-update` printed.
    fn parse(output: &[u8]) -> Self {
        #[derive(Deserialize)]
        struct Reply {
            data: Data,
        }
        #[derive(Deserialize)]
        struct Data {
            update: Option<LatestUpdate>,
        }
        match serde_json::from_slice::<Reply>(output) {
            Ok(reply) => match reply.data.update {
                None => Self::NoUpdate,
                Some(latest) if latest.phase.is_terminal() => Self::Ended(latest),
                Some(latest) => Self::Updating(latest),
            },
            Err(_) => Self::Silent,
        }
    }
}

/// How an update that is only watched from here ended.
#[derive(Debug, PartialEq, Eq)]
enum Ending {
    /// It installed this version.
    Installed(String),
    /// It stopped, for this reason.
    Stopped(String),
    /// The device never started it.
    NeverStarted,
    /// It is still going on.
    Updating,
    /// The device could not be asked.
    Unknown,
    /// The device answers again, but its cagents can't say how it ended.
    CannotSay,
}

/// How often a device is asked how its update is going.
const LOOK_EVERY: Duration = Duration::from_secs(5);
/// How long a device that doesn't answer, or can't say, is asked again.
const LOOK_FOR: Duration = Duration::from_secs(2 * 60);
/// How long an update handed over just before the link was lost has to show
/// up on the device's record.
const STARTS_WITHIN: Duration = Duration::from_secs(15);
/// How long an update that is still going on is watched, from when it last
/// waited for chats: that has a limit of its own there. The device ends the
/// record of one whose worker is gone.
const WATCH_FOR: Duration = Duration::from_secs(45 * 60);

/// Watches a device's update until it ends. `pause` waits before the next look
/// and returns how long the watch has lasted. That it is still going on is
/// reported once, and what it waits for whenever that changes.
fn watch(
    before: Option<&str>,
    mut look: impl FnMut() -> io::Result<Look>,
    mut pause: impl FnMut() -> Duration,
    progress: &mut dyn FnMut(Step),
) -> Ending {
    let mut elapsed = Duration::ZERO;
    let mut answered = Duration::ZERO;
    let mut missing_since = None;
    let mut waited_until = Duration::ZERO;
    let mut reported = None;
    loop {
        match look() {
            Ok(Look::Updating(latest)) => {
                answered = elapsed;
                missing_since = None;
                let waits = (latest.phase == UpdatePhase::WaitingForIdle).then_some(latest.message);
                if waits.is_some() {
                    waited_until = elapsed;
                } else if elapsed - waited_until >= WATCH_FOR {
                    return Ending::Updating;
                }
                if reported.as_ref() != Some(&waits) {
                    progress(waits.as_deref().map_or(Step::Following, Step::Waiting));
                    reported = Some(waits);
                }
            }
            Ok(Look::Ended(latest)) if Some(latest.id.as_str()) != before => {
                return if latest.phase == UpdatePhase::Complete {
                    Ending::Installed(latest.version)
                } else {
                    Ending::Stopped(latest.message)
                };
            }
            Ok(Look::NoUpdate | Look::Ended(_)) => {
                answered = elapsed;
                let since = *missing_since.get_or_insert(elapsed);
                if elapsed - since >= STARTS_WITHIN {
                    return Ending::NeverStarted;
                }
            }
            silent @ (Ok(Look::Silent) | Err(_)) => {
                if elapsed - answered >= LOOK_FOR {
                    return if silent.is_ok() {
                        Ending::CannotSay
                    } else {
                        Ending::Unknown
                    };
                }
            }
        }
        elapsed = pause();
    }
}

fn verify_update(
    device: &Device,
    version: &str,
    daemon: Daemon<String>,
    probe: impl FnOnce() -> io::Result<Remote>,
) -> io::Result<()> {
    let name = &device.name;
    match daemon {
        Daemon::Stopped => verify_selected_installation(device, version, probe()?),
        Daemon::Compatible(actual) if actual == version => Ok(()),
        Daemon::Compatible(actual) => Err(io::Error::other(format!(
            "{name} still runs cagents {actual} after the update to {version}. Run `cagents --device {name} daemon status` to inspect the serving daemon."
        ))),
        Daemon::Speaks(actual) => Err(io::Error::other(format!(
            "{name}'s update finished, but its daemon still speaks protocol {actual}, not {PROTOCOL_VERSION}. Run `cagents --device {name} daemon status` to see what it runs."
        ))),
        Daemon::Unknown(error) => Err(io::Error::other(format!(
            "{name}'s update finished, but this computer could not reach its daemon: {error}"
        ))),
    }
}

fn verify_selected_installation(
    device: &Device,
    version: &str,
    selected: Remote,
) -> io::Result<()> {
    if selected.off_path {
        return Err(io::Error::other(selected.missing_profile_message(device)));
    }
    if selected.protocol == Some(PROTOCOL_VERSION)
        && selected.installation.as_ref().is_some_and(|installation| {
            installation.marked
                && installation.current.as_deref() == Some(version)
                && selected.resolved.as_deref()
                    == Some(
                        format!("{}/versions/{version}/bin/cagents", installation.prefix).as_str(),
                    )
        })
    {
        return Ok(());
    }
    Err(io::Error::other(format!(
        "Could not verify that {} selected cagents {version}. Check that its SSH executable ({}) resolves to the installer-selected build.",
        device.name, device.executable,
    )))
}

/// The published release that `action` depends on, which is looked up here so
/// that a command is only given when it leads to one this computer can use.
/// An action that is a command to run on the device is refused with it.
fn verify_release(
    device: &Device,
    version: &str,
    action: &Action,
) -> io::Result<Option<(String, String)>> {
    if let Action::LinuxInstaller { reason, installer } = action {
        let release = crate::update::linux_device_release(version);
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            linux_installer(&device.name, reason, *installer, release),
        ));
    }
    if !matches!(action, Action::MacRelease { .. } | Action::MacInstaller) {
        return Ok(None);
    }
    let (version, digest) = crate::update::macos_device_release(version).map_err(|error| {
        io::Error::other(format!(
            "Could not verify the Apple Silicon release for {}: {error}",
            device.name
        ))
    })?;
    if *action == Action::MacInstaller {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            Blocked {
                reason: format!(
                    "Install cagents {version} on {} with the macOS installer. Run this on the Mac:",
                    device.name
                ),
                command: Some(crate::update::installer_command(Some(&version))),
            },
        ));
    }
    Ok(Some((version, digest)))
}

/// Why this computer can't send its cagents to the Linux device `name`, for
/// `reason`, and what installs `release` there instead, when there is one.
fn linux_installer(
    name: &str,
    reason: &str,
    installer: LinuxInstaller,
    release: Result<String, UpdateError>,
) -> Blocked {
    match release {
        Ok(version) => Blocked {
            reason: format!("{reason} Run this on {name} instead:"),
            command: Some(installer.command(&version)),
        },
        Err(error) => Blocked {
            reason: format!(
                "{reason} Couldn't find a release to install on {name} instead: {error}"
            ),
            command: None,
        },
    }
}

/// The build this executable belongs to.
struct Local {
    version: String,
    /// Where it is installed, or why it can't be sent to a Linux device.
    root: Result<PathBuf, String>,
}

impl Local {
    fn current() -> io::Result<Self> {
        let version = crate::version().to_owned();
        if !LINUX_BUILD {
            return Ok(Self {
                version,
                root: Err(
                    "This computer's cagents can't run on Linux, so it can't be sent there.".into(),
                ),
            });
        }
        let executable = crate::process::current_executable()?;
        let Ok(layout) = crate::update::locate(&executable) else {
            return Ok(Self {
                version,
                root: Err(format!(
                    "This computer's cagents ({}) wasn't installed with install.sh, so it can't be sent to other computers.",
                    executable.display()
                )),
            });
        };
        // A build copied into another version's tree must not pass for it.
        if layout.version_root.file_name() != Some(version.as_ref()) {
            return Err(io::Error::other(format!(
                "this executable reports version {version} but is installed as {}",
                layout.version_root.display()
            )));
        }
        Ok(Self {
            version,
            root: Ok(layout.version_root),
        })
    }

    fn root(&self) -> io::Result<&Path> {
        self.root
            .as_deref()
            .map_err(|reason| io::Error::new(io::ErrorKind::Unsupported, reason.clone()))
    }

    /// The newest glibc symbol version any executable or library in this
    /// build needs, with the file that needs it: the browser host's runtime
    /// in `bin/browser/` included.
    fn required_glibc(&self) -> io::Result<Option<(Vec<u32>, String)>> {
        let bin = self.root()?.join("bin");
        let mut newest: Option<(Vec<u32>, String)> = None;
        let mut directories = vec![bin.clone()];
        while let Some(directory) = directories.pop() {
            for entry in fs::read_dir(directory)? {
                let entry = entry?;
                let kind = entry.file_type()?;
                if kind.is_dir() {
                    directories.push(entry.path());
                    continue;
                }
                if !kind.is_file() {
                    continue;
                }
                let path = entry.path();
                for version in glibc_versions(&path)? {
                    if newest.as_ref().is_none_or(|(known, _)| version > *known) {
                        let name = path.strip_prefix(&bin).unwrap_or(&path);
                        newest = Some((version, name.to_string_lossy().into_owned()));
                    }
                }
            }
        }
        Ok(newest)
    }
}

/// The `GLIBC_x.y` versions an ELF executable needs, read from its version
/// requirements without loading the whole file. Not an ELF file: none.
fn glibc_versions(path: &Path) -> io::Result<Vec<Vec<u32>>> {
    use object::read::elf::ElfFile64;
    let file = fs::File::open(path)?;
    let mut magic = [0u8; 4];
    if (&file).read_exact(&mut magic).is_err() || magic != *b"\x7fELF" {
        return Ok(Vec::new());
    }
    let cache = object::ReadCache::new(file);
    let invalid = |error: object::Error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: {error}", path.display()),
        )
    };
    let elf = ElfFile64::<object::Endianness, _>::parse(&cache).map_err(invalid)?;
    let endian = elf.endian();
    let sections = elf.elf_section_table();
    let Some((mut needs, link)) = sections.gnu_verneed(endian, &cache).map_err(invalid)? else {
        return Ok(Vec::new());
    };
    let strings = sections.strings(endian, &cache, link).map_err(invalid)?;
    let mut versions = Vec::new();
    while let Some((_, mut auxiliary)) = needs.next().map_err(invalid)? {
        while let Some(aux) = auxiliary.next().map_err(invalid)? {
            let name = aux.name(endian, strings).map_err(invalid)?;
            if let Some(version) = std::str::from_utf8(name)
                .ok()
                .and_then(|name| name.strip_prefix("GLIBC_"))
                .and_then(parse_version)
            {
                versions.push(version);
            }
        }
    }
    Ok(versions)
}

fn parse_version(text: &str) -> Option<Vec<u32>> {
    text.split('.').map(|part| part.parse().ok()).collect()
}

fn display_version(version: &[u32]) -> String {
    version
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(".")
}

/// What the device's shell reports about it and its cagents installation.
#[derive(Debug, Default, PartialEq, Eq)]
struct Remote {
    os: String,
    arch: String,
    glibc: Option<Vec<u32>>,
    home: String,
    /// The CLI the device's executable resolves to, symlinks followed.
    resolved: Option<String>,
    /// The device's executable was not found; the CLI is the one at the
    /// installer's default path.
    off_path: bool,
    default_prefix: String,
    installation: Option<Installation>,
    /// The installed Mac can require a particular verified release digest.
    signed_release_updates: bool,
    /// What `daemon protocol-version` of the device's CLI printed.
    protocol: Option<u16>,
    /// The number of the account SSH signs in to.
    uid: Option<u32>,
    /// That account has no folder for its running programs, which cagents
    /// can't start without.
    no_runtime: bool,
    /// The device runs systemd, which can make that folder.
    systemd: bool,
    /// The space left where cagents is, or would be, installed.
    free_kib: Option<u64>,
}

/// An `install.sh` installation on the device.
#[derive(Debug, Default, PartialEq, Eq)]
struct Installation {
    prefix: String,
    /// Whether the prefix carries the installer's root marker.
    marked: bool,
    /// The version `current` serves.
    current: Option<String>,
    /// Whether the version this computer runs is already installed there.
    has_wanted: bool,
    /// The version that tree was staged beside, if it was staged.
    wanted_staged_beside: Option<String>,
}

const PROBE: &str = r#"
field() { printf '%s=%s\n' "$1" "$2"; }
resolve_macos_cli() {
    file=$1
    case $file in /*) ;; *) file=$PWD/$file ;; esac
    remaining=40
    while [ "$remaining" -gt 0 ]; do
        directory=$(CDPATH= cd -P "${file%/*}/" && pwd -P) || return 1
        file=${directory%/}/${file##*/}
        if [ ! -L "$file" ]; then
            [ -x "$file" ] || return 1
            printf '%s\n' "$file"
            return
        fi
        link=$(readlink "$file") || return 1
        case $link in /*) file=$link ;; *) file=$directory/$link ;; esac
        remaining=$((remaining - 1))
    done
    return 1
}
os=$(uname -s)
field os "$os"
field arch "$(uname -m)"
field home "$HOME"
case $os in
    Darwin) prefix="$HOME/Library/Application Support/cagents-install" ;;
    *)
        field glibc "$(getconf GNU_LIBC_VERSION 2>/dev/null)"
        prefix=${XDG_DATA_HOME:-$HOME/.local/share}/cagents-install
        ;;
esac
field default_prefix "$prefix"
path=$(find_cagents "$exe") || path=
if [ -z "$path" ] && [ -x "$prefix/current/bin/cagents" ]; then
    path=$prefix/current/bin/cagents
    field off_path 1
fi
resolved=
if [ -n "$path" ]; then
    case $os in
        Darwin) resolved=$(resolve_macos_cli "$path" 2>/dev/null) || resolved= ;;
        *) resolved=$(readlink -f "$path" 2>/dev/null) || resolved= ;;
    esac
fi
field resolved "$resolved"
case $resolved in
    */versions/*/bin/cagents)
        root=${resolved%/bin/cagents}
        prefix=${root%/versions/*}
        field prefix "$prefix"
        [ ! -f "$prefix/.cagents-install-root" ] || field marked 1
        current=$(readlink "$prefix/current" 2>/dev/null) || current=
        field current "${current#versions/}"
        if [ -d "$prefix/versions/$wanted" ]; then
            field has_wanted 1
            field wanted_staged_beside "$(cat "$prefix/versions/$wanted/$marker" 2>/dev/null)"
        fi
        ;;
esac
if [ -n "$resolved" ]; then
    field protocol "$("$resolved" daemon protocol-version 2>/dev/null)"
    if [ "$os" = Darwin ] && [ -f "$prefix/.cagents-install-root" ] &&
        "$prefix/current/bin/cagents" daemon upgrade --help 2>/dev/null | grep -q -e --require-release
    then
        field signed_release_updates 1
    fi
fi
uid=$(id -u 2>/dev/null) || uid=
field uid "$uid"
if [ "$os" = Linux ] && [ -n "$uid" ] && [ -z "${XDG_RUNTIME_DIR+set}" ] &&
    [ ! -e "/run/user/$uid" ]
then
    field no_runtime 1
    [ ! -d /run/systemd/system ] || field systemd 1
fi
# A disk that doesn't answer hangs what comes next, which can go unsaid.
field answered 1
case $prefix in
    /*)
        directory=$prefix
        while [ -n "$directory" ] && [ ! -d "$directory" ]; do
            directory=${directory%/*}
        done
        field free_kib "$(LC_ALL=C df -Pk "${directory:-/}" 2>/dev/null | LC_ALL=C awk 'NR == 2 { print $4 }')"
        ;;
esac
"#;

/// How long the device has to answer [`PROBE`], signing in included.
const PROBE_WITHIN: Duration = Duration::from_secs(60);

fn probe_script(executable: &str, wanted: &str) -> String {
    format!(
        "exe={}\nwanted={}\nmarker={STAGED_MARKER}\n{FIND_REMOTE_CLI}\n{PROBE}",
        remote_executable(executable),
        quote(wanted)
    )
}

/// The device's own name for its system or architecture, which messages
/// repeat, when it is one short plain word.
fn plain_word(value: &str) -> String {
    let plain = value.len() <= 32
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte));
    if plain {
        value.to_owned()
    } else {
        String::new()
    }
}

/// The end of what SSH printed, as one line of plain text, unless it printed
/// nothing.
fn said(stderr: &[u8]) -> Option<String> {
    const LIMIT: usize = 400;
    let text: String = String::from_utf8_lossy(stderr)
        .chars()
        .filter(|character| !crate::names::is_bidi_control(*character))
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect();
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let cut = line.chars().count().saturating_sub(LIMIT);
    match cut {
        0 => (!line.is_empty()).then_some(line),
        _ => Some(format!("…{}", line.chars().skip(cut).collect::<String>())),
    }
}

impl Remote {
    /// Whether the inspection ran there, rather than something else that
    /// answered in its place, such as a menu the account starts with.
    fn inspected(&self) -> bool {
        !self.os.is_empty() && !self.arch.is_empty()
    }

    /// An inspection fallback exists, but the bridge cannot invoke it through
    /// the executable this device profile currently selects.
    fn missing_profile_message(&self, device: &Device) -> String {
        format!(
            "Could not find the SSH executable ({}) on {}. Set this device's executable to {}/current/bin/cagents.",
            device.executable, device.name, self.default_prefix
        )
    }

    fn probe(session: &Session, device: &Device, wanted: &str) -> io::Result<Self> {
        Self::probe_within(session, device, wanted, PROBE_WITHIN)
    }

    fn probe_within(
        session: &Session,
        device: &Device,
        wanted: &str,
        limit: Duration,
    ) -> io::Result<Self> {
        let script = probe_script(&device.executable, wanted);
        let output = session.script_within(&script, Some(limit))?;
        let answer = String::from_utf8_lossy(&output.stdout);
        if output.status.success() {
            return Ok(Self::parse(&answer));
        }
        // Only the time limit ends SSH itself. What was said by then is
        // enough once everything that must be known was.
        if output.status.code().is_none() {
            if answer.lines().any(|line| line == "answered=1") {
                return Ok(Self::parse(&answer));
            }
            let mut message = format!(
                "{} didn't say what it runs within {} seconds.",
                session.name,
                limit.as_secs()
            );
            // It may have waited for a key to be touched or a link to be opened.
            if let Some(said) = said(&output.stderr) {
                message.push_str(&format!(" SSH said: {said}"));
            }
            return Err(io::Error::new(io::ErrorKind::TimedOut, message));
        }
        Err(session.failure("inspect", &output))
    }

    fn parse(text: &str) -> Self {
        let mut remote = Self::default();
        let mut installation: Option<Installation> = None;
        let some = |value: &str| (!value.is_empty()).then(|| value.to_owned());
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            match key {
                "os" => remote.os = plain_word(value),
                "arch" => remote.arch = plain_word(value),
                "glibc" => {
                    remote.glibc = value
                        .strip_prefix("glibc ")
                        .and_then(|version| parse_version(version.trim()));
                }
                "home" => remote.home = value.to_owned(),
                "default_prefix" => remote.default_prefix = value.to_owned(),
                "off_path" => remote.off_path = value == "1",
                "resolved" => remote.resolved = some(value),
                "protocol" => remote.protocol = value.trim().parse().ok(),
                "signed_release_updates" => remote.signed_release_updates = value == "1",
                "uid" => remote.uid = value.parse().ok(),
                "no_runtime" => remote.no_runtime = value == "1",
                "systemd" => remote.systemd = value == "1",
                "free_kib" => remote.free_kib = value.parse().ok(),
                "prefix" => {
                    installation = Some(Installation {
                        prefix: value.to_owned(),
                        ..Installation::default()
                    });
                }
                _ => {
                    let Some(installation) = installation.as_mut() else {
                        continue;
                    };
                    match key {
                        "marked" => installation.marked = value == "1",
                        "current" => installation.current = some(value),
                        "has_wanted" => installation.has_wanted = value == "1",
                        "wanted_staged_beside" => installation.wanted_staged_beside = some(value),
                        _ => {}
                    }
                }
            }
        }
        remote.installation = installation;
        remote
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Nothing,
    /// The build is already on the device; only its daemon needs handing over.
    Upgrade {
        cli: String,
    },
    /// Let the installed Mac fetch and apply a specific signed release.
    MacRelease {
        cli: String,
    },
    /// This Mac needs the supported manual installer entry point.
    MacInstaller,
    /// This Linux device can't be sent the build, for `reason`, and takes a
    /// release with `installer` instead.
    LinuxInstaller {
        reason: String,
        installer: LinuxInstaller,
    },
    /// Send the build, stage it under `prefix`, then hand the daemon over
    /// unless there was no installation to hand over from.
    Install {
        prefix: String,
        upgrade: bool,
    },
}

#[derive(Debug, PartialEq, Eq)]
struct Plan {
    action: Action,
    note: Option<String>,
}

/// The version and protocol facts this computer knows about itself, apart
/// from the files it reads to learn them.
trait Build {
    fn version(&self) -> &str;
    /// Why it can't be sent to a Linux device, when it can't.
    fn unsendable(&self) -> Option<&str>;
    fn required_glibc(&self) -> io::Result<Option<(Vec<u32>, String)>>;
    /// The space its files take once they are unpacked.
    fn unpacked_kib(&self) -> io::Result<u64>;
}

impl Build for Local {
    fn version(&self) -> &str {
        &self.version
    }
    fn unsendable(&self) -> Option<&str> {
        self.root.as_ref().err().map(String::as_str)
    }

    fn required_glibc(&self) -> io::Result<Option<(Vec<u32>, String)>> {
        Local::required_glibc(self)
    }

    fn unpacked_kib(&self) -> io::Result<u64> {
        unpacked_kib(self.root()?)
    }
}

/// Decides what bringing the device to `local` takes, refusing anything
/// that would downgrade it or install a build it cannot run, before a single
/// byte is sent.
fn plan(
    device: &Device,
    local: &dyn Build,
    remote: &Remote,
    daemon: &Daemon<Option<String>>,
) -> io::Result<Plan> {
    let name = &device.name;
    let version = local.version();
    let refuse = |message: String| Err(io::Error::new(io::ErrorKind::Unsupported, message));
    match daemon {
        // Usable as it is, and still brought up to date.
        _ if remote.resolved.is_some()
            && !remote.off_path
            && usable_older(version, remote, daemon).is_some() => {}
        Daemon::Compatible(_) => {
            return Ok(Plan {
                action: Action::Nothing,
                note: None,
            });
        }
        Daemon::Stopped | Daemon::Unknown(_)
            if remote.off_path && remote.protocol == Some(PROTOCOL_VERSION) =>
        {
            return refuse(remote.missing_profile_message(device));
        }
        Daemon::Stopped if remote.protocol == Some(PROTOCOL_VERSION) => {
            // Its daemon starts with the next connection, at this protocol.
            return Ok(Plan {
                action: Action::Nothing,
                note: None,
            });
        }
        Daemon::Unknown(error) if remote.protocol == Some(PROTOCOL_VERSION) => {
            // This build is already there; sending it again cannot help reach
            // its daemon.
            return Ok(Plan {
                action: Action::Nothing,
                note: Some(format!(
                    "This computer could not reach {name}'s daemon: {error}"
                )),
            });
        }
        _ => {}
    }
    if let Some(actual) = newer(remote, daemon) {
        return refuse(format!(
            "{name} has a newer cagents (protocol {actual}) than this computer (protocol {PROTOCOL_VERSION}). A device is never downgraded; update cagents on this computer, then connect again."
        ));
    }
    if remote.os == "Darwin" && remote.arch == "arm64" {
        let installed_link = format!("{}/.local/bin/cagents", remote.home);
        let installation = remote.installation.as_ref().filter(|found| found.marked);
        if let Some(current) = installation.and_then(|found| found.current.as_deref()) {
            let selected = semver::Version::parse(current).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::Unsupported,
                    format!("Could not tell which version of cagents {name} selects. Review the installation on the Mac before reconnecting."),
                )
            })?;
            let desired = semver::Version::parse(version).map_err(io::Error::other)?;
            match selected.cmp_precedence(&desired) {
                std::cmp::Ordering::Greater => {
                    return refuse(format!(
                        "{name} already selects cagents {current}. Update this computer before reconnecting."
                    ));
                }
                std::cmp::Ordering::Equal => {
                    return refuse(format!(
                        "{name} already selects cagents {current}, but the serving daemon could not be verified with it. Review the installation on the Mac before reconnecting."
                    ));
                }
                std::cmp::Ordering::Less => {}
            }
        }
        let action = match installation {
            Some(installation) if remote.signed_release_updates => Action::MacRelease {
                cli: format!("{}/current/bin/cagents", installation.prefix),
            },
            _ => Action::MacInstaller,
        };
        return Ok(Plan {
            action,
            note: remote
                .off_path
                .then(|| unreachable_note(device, &installed_link)),
        });
    }
    if !remote.inspected() {
        return Err(io::Error::other(format!(
            "{name} was reached, but didn't say what system it runs. Your account there may start a menu or a fixed command instead of the ones SSH sends."
        )));
    }
    if remote.os != "Linux" || remote.arch != "x86_64" {
        return refuse(format!(
            "{name} is a {} {} computer, and there is no cagents for it. cagents runs on x86-64 Linux with glibc and on Apple Silicon Macs.",
            remote.os, remote.arch
        ));
    }
    let Some(theirs) = &remote.glibc else {
        return refuse(format!(
            "{name} did not report a GNU C library version, and cagents needs glibc {} or newer. It can't run on a system without it, such as Alpine.",
            display_version(RELEASE_GLIBC)
        ));
    };
    let runs = matches!(daemon, Daemon::Speaks(_));
    let installed_link = format!("{}/.local/bin/cagents", remote.home);
    let path_note = remote
        .off_path
        .then(|| unreachable_note(device, &installed_link));
    // What to run there when this computer's own build can't be sent.
    let instead = |reason: String| {
        if theirs.as_slice() < RELEASE_GLIBC {
            return refuse(format!(
                "{reason} cagents needs glibc {} or newer, and {name} has {}. Upgrade the system on {name} first.",
                display_version(RELEASE_GLIBC),
                display_version(theirs)
            ));
        }
        let Some(installer) = linux_installer_for(remote, runs) else {
            return refuse(format!("{reason} Update cagents on {name} itself."));
        };
        refuse_doomed_install(device, local, remote, runs)?;
        Ok(Plan {
            action: Action::LinuxInstaller { reason, installer },
            note: path_note.clone(),
        })
    };
    if let Some(resolved) = &remote.resolved
        && !remote
            .installation
            .as_ref()
            .is_some_and(|found| found.marked)
    {
        return if crate::update::from_debian_package(resolved) {
            instead(format!(
                "cagents on {name} is the Debian package, which can't be updated from here."
            ))
        } else {
            refuse(format!(
                "cagents on {name} ({resolved}) was not installed with install.sh, so this computer cannot update it. Update it on {name}, or replace it with an install.sh installation."
            ))
        };
    }
    if let Some(reason) = local.unsendable() {
        return instead(reason.to_owned());
    }
    if let Some((needed, executable)) = local.required_glibc()?
        && needed > *theirs
    {
        return instead(format!(
            "This computer's build needs glibc {} ({executable}), but {name} has glibc {}.",
            display_version(&needed),
            display_version(theirs)
        ));
    }
    let Some(installation) = remote
        .installation
        .as_ref()
        .filter(|_| remote.resolved.is_some())
    else {
        // Nothing to hand over from: an ordinary first install.
        refuse_doomed_install(device, local, remote, false)?;
        return Ok(Plan {
            action: Action::Install {
                prefix: remote.default_prefix.clone(),
                upgrade: false,
            },
            note: (!leads_to(device, &installed_link))
                .then(|| unreachable_note(device, &installed_link)),
        });
    };
    let prefix = &installation.prefix;
    let action = if installation.current.as_deref() == Some(version) {
        // Installed and served, but its daemon was left running the build
        // before: the installer defers an incompatible replacement.
        Action::Upgrade {
            cli: format!("{prefix}/current/bin/cagents"),
        }
    } else if installation.has_wanted
        && installation.wanted_staged_beside.is_some()
        && installation.wanted_staged_beside == installation.current
    {
        // Staged by an earlier run that stopped before the handover.
        Action::Upgrade {
            cli: format!("{prefix}/versions/{version}/bin/cagents"),
        }
    } else {
        refuse_doomed_install(device, local, remote, runs)?;
        Action::Install {
            prefix: prefix.clone(),
            upgrade: true,
        }
    };
    Ok(Plan {
        action,
        note: path_note,
    })
}

/// The oldest glibc that published Linux releases run on, as install.sh asks.
const RELEASE_GLIBC: &[u32] = &[2, 35];

/// What installs a release on the Linux device in place of an update from
/// here, unless its cagents came from somewhere a release would not replace.
/// `runs` is whether its background service has to be brought along.
fn linux_installer_for(remote: &Remote, runs: bool) -> Option<LinuxInstaller> {
    match (&remote.resolved, &remote.installation) {
        (None, _) => Some(LinuxInstaller::Script { running: false }),
        (Some(resolved), _) if crate::update::from_debian_package(resolved) => {
            Some(LinuxInstaller::Package)
        }
        // The installer would put it beside one in a folder of its own.
        (Some(_), Some(installation))
            if installation.marked && installation.prefix == remote.default_prefix =>
        {
            Some(LinuxInstaller::Script { running: runs })
        }
        _ => None,
    }
}

/// Refuses to send a build that the device's installer would turn down, or
/// whose daemon couldn't start there. `runs` is whether one runs there now.
/// What the device didn't say refuses nothing: the installer looks again.
fn refuse_doomed_install(
    device: &Device,
    local: &dyn Build,
    remote: &Remote,
    runs: bool,
) -> io::Result<()> {
    let name = &device.name;
    let refuse = |reason: String, command: Option<&str>| {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            Blocked {
                reason,
                command: command.map(str::to_owned),
            },
        ))
    };
    if remote.uid == Some(0) {
        return refuse(
            format!(
                "You sign in to {name} as root, and cagents runs only in an ordinary account. Make one on {name} that accepts your SSH key, if there is none, and use that account in the address of {name}."
            ),
            None,
        );
    }
    if remote.no_runtime && !runs {
        return if remote.systemd {
            refuse(
                format!(
                    "cagents can't start on {name}: signing in over SSH gives your account no folder for running programs there. Run this on {name}, signed in as the account you use over SSH, to have one from now on:"
                ),
                Some(r#"sudo loginctl enable-linger "$USER""#),
            )
        } else {
            refuse(
                format!(
                    "cagents can't start on {name}: your account has no folder for running programs there, as {name} doesn't use systemd. Set up elogind on {name}, which makes one when you sign in over SSH, or have SSH commands there get XDG_RUNTIME_DIR set to a folder that only your account can open."
                ),
                None,
            )
        };
    }
    // What this computer's build takes says nothing of another's.
    if let Some(free) = remote.free_kib
        && local.unsendable().is_none()
    {
        let needed = local.unpacked_kib()?;
        if free < needed {
            return refuse(
                format!(
                    "cagents takes {} MB on {name}, and the disk it goes on has {} MB left. Free some space there.",
                    needed.div_ceil(1024),
                    free / 1024
                ),
                None,
            );
        }
    }
    Ok(())
}

/// Whether a first install will be reachable through this profile.
fn leads_to(device: &Device, installed_link: &str) -> bool {
    device.executable == installed_link
        || matches!(
            device.executable.as_str(),
            DEFAULT_EXECUTABLE | "~/.local/bin/cagents"
        )
}

/// What to do when the device's configured executable does not lead to the
/// CLI this command installs or found.
fn unreachable_note(device: &Device, installed: &str) -> String {
    let name = &device.name;
    if device.executable == "cagents" {
        format!(
            "If connecting to {name} fails, cagents is not on the PATH SSH commands get there: set this device's executable to {installed}."
        )
    } else {
        format!(
            "This device's executable, {}, was not found on {name}. Set it to {installed}.",
            device.executable
        )
    }
}

/// The device's protocol when its daemon or its installed CLI, whichever is
/// newer, is newer than this computer's: a stopped daemon or a deferred
/// install must not hide a newer build.
fn newer<Build>(remote: &Remote, daemon: &Daemon<Build>) -> Option<u16> {
    [
        match daemon {
            Daemon::Speaks(actual) => Some(*actual),
            _ => None,
        },
        remote.protocol,
    ]
    .into_iter()
    .flatten()
    .max()
    .filter(|actual| *actual > PROTOCOL_VERSION)
}

/// The release a device already usable from this computer runs, when it is
/// older than `ours`. A stopped daemon's is the one its CLI would start.
/// Builds of one release can't be told apart by age, and one that has a newer
/// release installed is waiting for that instead.
fn usable_older<'a>(
    ours: &str,
    remote: &'a Remote,
    daemon: &'a Daemon<Option<String>>,
) -> Option<&'a str> {
    let installed = remote
        .installation
        .as_ref()
        .and_then(|found| found.current.as_deref());
    if installed.is_some_and(|installed| is_older_release(ours, installed)) {
        return None;
    }
    match daemon {
        Daemon::Compatible(version) => version.as_deref(),
        Daemon::Stopped if remote.protocol == Some(PROTOCOL_VERSION) => installed,
        _ => None,
    }
    .filter(|version| is_older_release(version, ours))
}

/// Whether build `version` is of an older release than build `than`. Neither
/// is when one can't be read, or they are builds of one release.
pub fn is_older_release(version: &str, than: &str) -> bool {
    match (
        semver::Version::parse(version),
        semver::Version::parse(than),
    ) {
        (Ok(version), Ok(than)) => version.cmp_precedence(&than).is_lt(),
        _ => false,
    }
}

/// A daemon that answers but can't name its build is still a compatible one.
fn daemon_state(socket: io::Result<Option<PathBuf>>) -> io::Result<Daemon<Option<String>>> {
    inspect_daemon(socket, |mut client| Ok(client.daemon_version().ok()))
}

fn daemon_build(socket: io::Result<Option<PathBuf>>) -> io::Result<Daemon<String>> {
    inspect_daemon(socket, |mut client| client.daemon_version())
}

fn inspect_daemon<T>(
    socket: io::Result<Option<PathBuf>>,
    connected: impl FnOnce(ControlClient) -> Result<T, ControlError>,
) -> io::Result<Daemon<T>> {
    let socket = match socket {
        Ok(Some(socket)) => socket,
        Ok(None) => return Ok(Daemon::Unknown("no device is selected".into())),
        Err(error) => return Ok(Daemon::Unknown(error.to_string())),
    };
    Ok(match ControlClient::connect(&socket) {
        Ok(client) => match connected(client) {
            Ok(value) => Daemon::Compatible(value),
            Err(error) => Daemon::Unknown(error.to_string()),
        },
        Err(ControlError::UnsupportedVersion { actual }) => Daemon::Speaks(actual),
        Err(ControlError::DeviceIdentity(error)) => {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, error));
        }
        Err(_) if super::existing_daemon_missing() => Daemon::Stopped,
        Err(error) => Daemon::Unknown(error.to_string()),
    })
}

/// Makes a private staging directory for one upload. An update interrupted
/// mid-upload cannot remove its own, so this removes those left for hours.
const PREPARE: &str = r#"umask 077
base=${XDG_CACHE_HOME:-$HOME/.cache}/cagents
mkdir -p "$base" || exit
find "$base" -maxdepth 1 -name 'device-update.*' -type d -mmin +360 -exec rm -rf -- {} + 2>/dev/null
staging=$(mktemp -d "$base/device-update.XXXXXXXX") || exit
printf 'staging=%s\n' "$staging"
"#;

/// How long removing the staging directory may take. What was being sent when
/// the update was cancelled may have to drain first.
const REMOVE_WITHIN: Duration = Duration::from_secs(15);

/// SSH to the device for the length of one update. Its commands share one
/// authenticated connection; the daemon checks before and after go through
/// the device bridge's own.
struct Session {
    host: String,
    name: String,
    /// Holds the control socket; removed once the master has exited.
    _directory: tempfile::TempDir,
    control: Option<String>,
    update: Arc<Control>,
    /// A script that stands in for `ssh`.
    #[cfg(test)]
    fake_ssh: Option<PathBuf>,
}

/// How handing the device's daemon over went, short of the device refusing it.
#[derive(Debug, PartialEq, Eq)]
enum Handover {
    Finished,
    /// The device was already being updated.
    Busy,
    /// The link was lost. The device drives the update itself by then.
    LinkLost,
}

/// SSH's own exit status when it, rather than the command it ran, failed.
const SSH_FAILED: i32 = 255;

/// Whether SSH ended with `status` for want of its link, or was itself ended,
/// so that what its command did on the device isn't known.
fn link_lost(status: std::process::ExitStatus) -> bool {
    matches!(status.code(), None | Some(SSH_FAILED))
}

impl Session {
    fn open(device: &Device, update: Arc<Control>) -> io::Result<Self> {
        let runtime =
            crate::instance::runtime_directory()?.join(crate::instance::runtime_subdirectory());
        crate::secure_file::prepare_private_directory(&runtime)?;
        let directory = tempfile::Builder::new()
            .prefix("device-update-")
            .tempdir_in(&runtime)?;
        let control = control_path(directory.path(), 0);
        Ok(Self {
            host: device.host.clone(),
            name: device.name.clone(),
            _directory: directory,
            control,
            update,
            #[cfg(test)]
            fake_ssh: None,
        })
    }

    fn ssh(&self) -> Command {
        #[cfg(test)]
        if let Some(fake) = &self.fake_ssh {
            let mut command = Command::new("sh");
            command.arg(fake);
            return command;
        }
        ssh(self.control.as_deref())
    }

    /// `remote`, a command line the device's login shell parses.
    fn command(&self, remote: &str) -> Command {
        let mut command = self.ssh();
        command.args(["--", &self.host, remote]);
        command
    }

    /// Runs `script` in the device's POSIX shell; the login shell may not be
    /// one. A cancellation ends it.
    fn script(&self, script: &str) -> io::Result<std::process::Output> {
        self.script_within(script, None)
    }

    /// Runs `script` as [`Self::script`] does, and ends SSH once `limit` has
    /// passed. What the device printed by then is returned.
    fn script_within(
        &self,
        script: &str,
        limit: Option<Duration>,
    ) -> io::Result<std::process::Output> {
        let (written, output) =
            self.run("sh -s", limit, |stdin| stdin.write_all(script.as_bytes()))?;
        // A command that failed says why; that its input closed doesn't.
        if output.status.success() {
            written?;
        }
        Ok(output)
    }

    /// Runs `remote`, feeding it what `write` writes, and returns how that
    /// went beside its output. A cancellation ends it, and so does `limit`,
    /// counted from when all was written.
    fn run(
        &self,
        remote: &str,
        limit: Option<Duration>,
        write: impl FnOnce(&mut dyn Write) -> io::Result<()>,
    ) -> io::Result<(io::Result<()>, std::process::Output)> {
        self.update.check()?;
        let mut child = self
            .command(remote)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut stdin = child.stdin.take().expect("piped stdin");
        let mut stdout = child.stdout.take().expect("piped stdout");
        let mut stderr = child.stderr.take().expect("piped stderr");
        let child = Arc::new(Mutex::new(child));
        let _ends = self.update.ends(&child);
        let written = write(&mut stdin).and_then(|()| stdin.flush());
        drop(stdin);
        let mut output = (Vec::new(), Vec::new());
        // Its lock is taken only once it has closed both, so a cancellation
        // never waits for it.
        let read = std::thread::scope(|scope| {
            let (reading, over) = std::sync::mpsc::channel::<()>();
            if let Some(limit) = limit {
                let child = &child;
                scope.spawn(move || {
                    if over.recv_timeout(limit) == Err(RecvTimeoutError::Timeout) {
                        let _ = lock(child).kill();
                    }
                });
            }
            let errors = scope.spawn(|| stderr.read_to_end(&mut output.1));
            let read = stdout.read_to_end(&mut output.0);
            let errors = errors.join().expect("read SSH's errors");
            drop(reading);
            read.and(errors)
        });
        let status = lock(&child).wait()?;
        read?;
        self.update.check()?;
        Ok((
            written,
            std::process::Output {
                status,
                stdout: output.0,
                stderr: output.1,
            },
        ))
    }

    /// Runs `script` as [`Self::script`] does, but to its end: what it leaves
    /// on the device must be known even when the update was cancelled.
    fn whole_script(&self, script: &str) -> io::Result<std::process::Output> {
        let mut child = self
            .command("sh -s")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        child
            .stdin
            .take()
            .expect("piped stdin")
            .write_all(script.as_bytes())?;
        child.wait_with_output()
    }

    fn failure(&self, doing: &str, output: &std::process::Output) -> io::Error {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        io::Error::other(if detail.is_empty() {
            format!(
                "could not {doing} {} over SSH ({})",
                self.name, output.status
            )
        } else {
            format!("could not {doing} {} over SSH: {detail}", self.name)
        })
    }

    /// Writes stdin to `path` on the device, created private.
    fn upload(
        &self,
        path: &str,
        write: impl FnOnce(&mut dyn Write) -> io::Result<()>,
    ) -> io::Result<()> {
        let (written, output) = self.run(
            &format!("sh -c 'umask 077 && cat > \"$1\"' sh {}", quote(path)),
            None,
            write,
        )?;
        if !output.status.success() {
            return Err(self.failure("send files to", &output));
        }
        written
    }

    /// Sends this computer's build and stages it under `prefix` with its own
    /// installer, which also `selects` it on a device without one. Returns the
    /// archive's size.
    fn upload_and_stage(
        &self,
        local: &Local,
        prefix: &str,
        selects: bool,
        progress: &mut dyn FnMut(Step),
    ) -> io::Result<u64> {
        self.update.check()?;
        let output = self.whole_script(PREPARE)?;
        if !output.status.success() {
            if link_lost(output.status) {
                // It may have made one before the link was lost.
                self.leave("~/.cache/cagents/device-update.*");
            }
            return Err(self.failure("prepare", &output));
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let staging = stdout
            .lines()
            .find_map(|line| line.strip_prefix("staging="))
            .unwrap_or_default()
            .to_owned();
        if !staging.starts_with('/') {
            return Err(io::Error::other(format!(
                "{} returned an unusable staging directory",
                self.name
            )));
        }
        let result = self.stage_in(&staging, local, prefix, selects, progress);
        // The installer copies what it needs; the upload is only its input.
        if !self.remove(&staging, REMOVE_WITHIN) {
            self.leave(&staging);
        }
        result
    }

    /// Notes what may be left on the device, for a cancelled update to name.
    fn leave(&self, path: &str) {
        self.update.progress().left = Some(path.to_owned());
    }

    /// Removes the folder `path` from the device, even once the update was
    /// cancelled, and returns whether it is known to be gone. The link may be
    /// what stalled, so this doesn't wait for longer than `limit`.
    fn remove(&self, path: &str, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        let Ok(mut child) = self
            .command(&format!("rm -rf -- {}", quote(path)))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            return false;
        };
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return status.success(),
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Ok(None) | Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
            }
        }
    }

    fn stage_in(
        &self,
        staging: &str,
        local: &Local,
        prefix: &str,
        selects: bool,
        progress: &mut dyn FnMut(Step),
    ) -> io::Result<u64> {
        let version = &local.version;
        let archive_name = format!("cagents-{version}-{TARGET}.tar.gz");
        let archive = format!("{staging}/{archive_name}");
        let root = local.root()?;
        let total = tree_size(root)?;
        let mut digest = None;
        let mut sent = 0;
        self.upload(&archive, |stdin| {
            let mut out = Hashing {
                inner: stdin,
                hasher: Sha256::new(),
                bytes: 0,
            };
            let mut reported = Reported::default();
            pack(root, &format!("cagents-{version}"), &mut out, &mut |read| {
                if reported.due(read, total) {
                    progress(Step::Sending { read, total });
                }
            })?;
            sent = out.bytes;
            digest = Some(out.hasher.finalize());
            Ok(())
        })?;
        let digest = digest.expect("written archive");
        let checksum = crate::digest::hex(&digest);
        self.upload(&format!("{staging}/SHA256SUMS"), |stdin| {
            writeln!(stdin, "{checksum}  {archive_name}")
        })?;
        self.upload(&format!("{staging}/install.sh"), |stdin| {
            stdin.write_all(INSTALLER.as_bytes())
        })?;
        if selects {
            self.update.commit()?;
            progress(Step::Committed);
        } else {
            self.update.start_unpacking()?;
        }
        progress(Step::Installing);
        // The installer addresses someone at the device's desktop, so its
        // report is shown only when it fails.
        let output = self
            .command("sh -s")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .and_then(|mut child| {
                let written = child.stdin.take().expect("piped stdin").write_all(
                    format!(
                        "CAGENTS_ARCHIVE={archive} CAGENTS_CHECKSUMS={sums} exec sh {installer} --version {version} --prefix {prefix} --stage-for-upgrade </dev/null\n",
                        archive = quote(&archive),
                        sums = quote(&format!("{staging}/SHA256SUMS")),
                        installer = quote(&format!("{staging}/install.sh")),
                        version = quote(version),
                        prefix = quote(prefix),
                    )
                    .as_bytes(),
                );
                let output = child.wait_with_output()?;
                // One that failed says why; that its input closed doesn't.
                if output.status.success() {
                    written?;
                }
                Ok(output)
            });
        self.update.unpacked();
        let output = output?;
        if link_lost(output.status) {
            // The installer may well go on without anyone to report to.
            let name = &self.name;
            return Err(io::Error::other(if selects {
                format!(
                    "Lost the connection to {name} while it installed cagents {version}, so it isn’t known whether that finished. Try again to find out."
                )
            } else {
                format!(
                    "Lost the connection to {name} while it unpacked cagents {version}. It still runs its old version. Try again."
                )
            }));
        }
        if !output.status.success() {
            let report =
                String::from_utf8_lossy(&output.stdout) + String::from_utf8_lossy(&output.stderr);
            return Err(io::Error::other(format!(
                "{name}'s installer did not stage cagents {version} ({status}). Nothing on {name} changed unless it says so:\n{report}",
                name = self.name,
                status = output.status,
                report = report.trim_end()
            )));
        }
        Ok(sent)
    }

    /// Asks `cli`, on the device, about its latest update.
    fn look(&self, cli: &str) -> io::Result<Look> {
        let output = self.script(&format!(
            "exec {} --json daemon latest-update </dev/null\n",
            quote(cli)
        ))?;
        if link_lost(output.status) {
            Err(self.failure("reach", &output))
        } else if output.status.success() {
            Ok(Look::parse(&output.stdout))
        } else {
            Ok(Look::Silent)
        }
    }

    /// Watches the device's own update to its end and returns the version it
    /// installed.
    fn settle(
        &self,
        device: &Device,
        cli: &str,
        version: &str,
        before: Option<String>,
        progress: &mut dyn FnMut(Step),
    ) -> io::Result<String> {
        let started = Instant::now();
        let ending = watch(
            before.as_deref(),
            || {
                let look = self.look(cli)?;
                // A cagents too old to be asked is replaced by one that
                // serves `version` once the update is through.
                if look == Look::Silent
                    && let Ok(Daemon::Compatible(serving)) =
                        daemon_build(super::existing_socket_path())
                    && serving == version
                {
                    return Ok(Look::Ended(LatestUpdate {
                        id: String::new(),
                        version: serving,
                        phase: UpdatePhase::Complete,
                        message: String::new(),
                    }));
                }
                Ok(look)
            },
            || {
                std::thread::sleep(LOOK_EVERY);
                // Nobody is left to tell once looking was cancelled.
                match self.update.check() {
                    Ok(()) => started.elapsed(),
                    Err(_) => Duration::MAX,
                }
            },
            progress,
        );
        ended(&device.name, ending, before)
    }

    /// Has the device update itself to `version` with `cli`, and waits until
    /// that is through, also when the link to it is lost meanwhile.
    fn hand_over(
        &self,
        device: &Device,
        cli: &str,
        version: &str,
        release: Option<(&str, &str)>,
        options: Options,
        progress: &mut dyn FnMut(Step),
    ) -> io::Result<()> {
        let before = match self.look(cli)? {
            Look::Updating(_) => return Err(already_updating(device, None).into()),
            Look::Ended(latest) => Some(latest.id),
            Look::NoUpdate | Look::Silent => None,
        };
        self.update.commit()?;
        progress(Step::Committed);
        progress(Step::Upgrading);
        match self.upgrade(device, cli, release, options) {
            Ok(Handover::Finished) => return Ok(()),
            // What holds its lock need not be an update, so the one on record
            // may still be the one from before.
            Ok(Handover::Busy) => return Err(already_updating(device, before).into()),
            Ok(Handover::LinkLost) => progress(Step::LinkLost),
            // The command there gives up on a long wait before the update
            // does. At a terminal it may be the person who ended it.
            Err(error) if !options.yes => return Err(error),
            Err(error) => match self.look(cli) {
                Ok(Look::Updating(_)) => {}
                Ok(_) => return Err(error),
                // Without an answer, it may be going on.
                Err(_) => progress(Step::LinkLost),
            },
        }
        self.settle(device, cli, version, before, progress)
            .map(drop)
    }

    /// Hands the device's daemon over to the staged build through its own
    /// reviewed update. A person at a terminal answers its review there.
    fn upgrade(
        &self,
        device: &Device,
        cli: &str,
        release: Option<(&str, &str)>,
        options: Options,
    ) -> io::Result<Handover> {
        let interactive = !options.yes;
        let mut remote = format!("{} daemon upgrade", quote(cli));
        if let Some((version, digest)) = release {
            remote.push_str(&format!(
                " --version {} --require-release {} --require-protocol {PROTOCOL_VERSION}",
                quote(version),
                quote(digest)
            ));
        }
        if options.yes {
            remote.push_str(" --yes");
        }
        // Every device line reads `--interrupt`; those before interruption
        // became the default would otherwise wait for idle. Only a CLI that
        // has the choice is asked to wait (`update` refuses the others).
        remote.push_str(if options.wait_for_idle {
            " --wait-for-idle"
        } else {
            " --interrupt"
        });
        let mut command = self.ssh();
        if interactive {
            // The review prompts on a terminal; give it the person's.
            // It talks to the person; stdout is this command's result.
            command
                .arg("-t")
                .stdout(io::stderr())
                .stderr(Stdio::inherit());
        } else {
            // Relayed from pipes of its own: the window that reads this
            // command may close, and the device must not meet that.
            command
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
        }
        command.args(["--", &self.host, &remote]);
        let mut child = command.spawn()?;
        let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
        let busy = std::thread::scope(|scope| {
            if let Some(stdout) = stdout {
                scope.spawn(|| relay(stdout, io::stderr()));
            }
            stderr.is_some_and(|stderr| relay(stderr, io::stderr()))
        });
        let status = child.wait()?;
        if busy && !status.success() {
            return Ok(Handover::Busy);
        }
        // A device that refused says so and exits with a status of its own.
        if link_lost(status) {
            return Ok(Handover::LinkLost);
        }
        if !status.success() {
            let staged = if release.is_some() {
                ""
            } else {
                " The build stays staged there, so retrying sends nothing."
            };
            return Err(io::Error::other(format!(
                "{name}'s daemon did not switch to cagents {version}. The device reported the reason above.{staged}",
                name = device.name,
                version = release
                    .map(|(version, _)| version)
                    .unwrap_or(crate::version())
            )));
        }
        Ok(Handover::Finished)
    }
}

/// Passes on to `to` what the device's update says, to its end, and returns whether it refused
/// because another one is running there, which is left for the caller to say.
fn relay(output: impl Read, mut to: impl Write) -> bool {
    let refusal = format!("cagents: {}", UpdateError::Busy);
    let mut output = io::BufReader::new(output);
    let mut busy = false;
    let mut line = Vec::new();
    while output
        .read_until(b'\n', &mut line)
        .is_ok_and(|read| read > 0)
    {
        if line.trim_ascii() == refusal.as_bytes() {
            busy = true;
        } else {
            // Nobody may be left to read it, and the update goes on regardless.
            let _ = to.write_all(&line);
        }
        line.clear();
    }
    busy
}

/// What to tell the person about how the update of device `name` ended, or the
/// version it installed.
fn ended(name: &str, ending: Ending, before: Option<String>) -> io::Result<String> {
    let unsettled = |lost| Unsettled {
        device: name.to_owned(),
        lost,
        before: before.clone(),
    };
    match ending {
        Ending::Installed(version) => Ok(version),
        Ending::Stopped(reason) => Err(io::Error::other(format!(
            "{name}’s update did not finish: {reason}"
        ))),
        Ending::NeverStarted => Err(io::Error::other(format!("{name}’s update did not start."))),
        Ending::Updating => Err(unsettled(false).into()),
        Ending::Unknown => Err(unsettled(true).into()),
        // Trying again is safe, as the device refuses a second update.
        Ending::CannotSay => Err(io::Error::other(format!(
            "{name} can be reached, but its cagents can’t say how the update ended. Try again; {name} refuses if one is still running."
        ))),
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(control) = &self.control
            && Path::new(control).exists()
        {
            let _ = ssh(Some(control))
                .args(["-O", "exit", "--", &self.host])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

struct Hashing<W> {
    inner: W,
    hasher: Sha256,
    bytes: u64,
}

impl<W: Write> Write for Hashing<W> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(buffer)?;
        self.hasher.update(&buffer[..written]);
        self.bytes += written as u64;
        Ok(written)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Reports progress at whole-percent steps, at most every quarter second.
#[derive(Default)]
struct Reported {
    percent: Option<u64>,
    at: Option<Instant>,
}

impl Reported {
    fn due(&mut self, read: u64, total: u64) -> bool {
        let percent = read.saturating_mul(100) / total.max(1);
        let soon = self
            .at
            .is_some_and(|at| at.elapsed() < std::time::Duration::from_millis(250));
        if self.percent == Some(percent) || (soon && percent < 100) {
            return false;
        }
        self.percent = Some(percent);
        self.at = Some(Instant::now());
        true
    }
}

/// The tree's top-level entries the archive carries: everything but the
/// installer's own hidden markers, which describe this computer's install.
fn members(root: &Path) -> io::Result<Vec<PathBuf>> {
    let mut members = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if !entry.file_name().as_encoded_bytes().starts_with(b".") {
            members.push(entry.path());
        }
    }
    members.sort();
    Ok(members)
}

fn tree_size(root: &Path) -> io::Result<u64> {
    fn walk(path: &Path) -> io::Result<u64> {
        let metadata = fs::symlink_metadata(path)?;
        if metadata.is_dir() {
            let mut total = 0;
            for entry in fs::read_dir(path)? {
                total += walk(&entry?.path())?;
            }
            Ok(total)
        } else {
            Ok(metadata.len())
        }
    }
    members(root)?.iter().map(|member| walk(member)).sum()
}

/// The space install.sh's own check asks for the archive of `root`: whole
/// 4 KiB blocks, and one more, for each entry.
fn unpacked_kib(root: &Path) -> io::Result<u64> {
    const fn entry(size: u64) -> u64 {
        (size.div_ceil(4096) + 1) * 4
    }
    fn walk(path: &Path) -> io::Result<u64> {
        let metadata = fs::symlink_metadata(path)?;
        if !metadata.is_dir() {
            return Ok(entry(metadata.len()));
        }
        let mut total = entry(0);
        for child in fs::read_dir(path)? {
            total += walk(&child?.path())?;
        }
        Ok(total)
    }
    let members = members(root)?;
    Ok(entry(0)
        + members
            .iter()
            .map(|member| walk(member))
            .sum::<io::Result<u64>>()?)
}

/// Writes `root` as the release archive layout, `top/bin/…`, gzip
/// compressed, reporting the bytes of files read so far. Links and special
/// files are refused: an installed tree has none, and the installer would
/// refuse them too.
fn pack(root: &Path, top: &str, out: impl Write, read: &mut dyn FnMut(u64)) -> io::Result<()> {
    let mut archive = tar::Builder::new(flate2::write::GzEncoder::new(
        out,
        flate2::Compression::new(COMPRESSION),
    ));
    archive.mode(tar::HeaderMode::Deterministic);
    archive.follow_symlinks(false);
    append_directory(&mut archive, top, 0o755)?;
    let mut done = 0;
    for member in members(root)? {
        append(&mut archive, root, &member, top, &mut done, read)?;
    }
    archive.into_inner()?.finish()?.flush()
}

fn append<W: Write>(
    archive: &mut tar::Builder<W>,
    root: &Path,
    path: &Path,
    top: &str,
    done: &mut u64,
    read: &mut dyn FnMut(u64),
) -> io::Result<()> {
    let relative = path.strip_prefix(root).map_err(io::Error::other)?;
    let name = Path::new(top).join(relative);
    let metadata = fs::symlink_metadata(path)?;
    if metadata.is_dir() {
        append_directory(archive, &name.to_string_lossy(), metadata.mode())?;
        let mut entries = fs::read_dir(path)?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<io::Result<Vec<_>>>()?;
        entries.sort();
        for entry in entries {
            append(archive, root, &entry, top, done, read)?;
        }
        return Ok(());
    }
    if !metadata.is_file() {
        return Err(io::Error::other(format!(
            "{} is not a regular file; an installed build holds only files and directories",
            path.display()
        )));
    }
    let mut header = tar::Header::new_gnu();
    header.set_metadata_in_mode(&metadata, tar::HeaderMode::Deterministic);
    let file = fs::File::open(path)?;
    // The size is the open file's, so a file changing under us fails the
    // archive rather than corrupting it.
    header.set_size(file.metadata()?.len());
    let start = *done;
    let mut counting = Counting {
        inner: file,
        read: 0,
        report: &mut |bytes| read(start + bytes),
    };
    archive.append_data(&mut header, &name, &mut counting)?;
    *done = start + counting.read;
    Ok(())
}

/// install.sh accepts a directory entry only by a name ending in `/`.
fn append_directory<W: Write>(
    archive: &mut tar::Builder<W>,
    name: &str,
    mode: u32,
) -> io::Result<()> {
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Directory);
    // Deterministic mode, as for files: only the executable bits matter.
    header.set_mode(if mode & 0o111 != 0 { 0o755 } else { 0o644 });
    header.set_size(0);
    archive.append_data(&mut header, format!("{name}/"), io::empty())
}

struct Counting<'a, R> {
    inner: R,
    read: u64,
    report: &'a mut dyn FnMut(u64),
}

impl<R: Read> Read for Counting<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.inner.read(buffer)?;
        self.read += count as u64;
        (self.report)(self.read);
        Ok(count)
    }
}

#[cfg(test)]
mod tests;
