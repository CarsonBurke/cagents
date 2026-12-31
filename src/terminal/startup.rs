//! Daemon startup, readiness, and custody of the launch and update fences.

use std::{
    io,
    os::unix::{net::UnixStream, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{Arc, Mutex, PoisonError, mpsc},
    thread,
    time::{Duration, Instant},
};

use thiserror::Error;

use crate::control::{ControlError, is_timeout_error};
use crate::upgrade::handoff::{STARTUP_BASE, StartupInventory};

#[cfg(any(
    target_os = "macos",
    all(test, not(any(feature = "host", feature = "ui")))
))]
use super::ipc::client_session::connect_until_with_owner;
use super::ipc::{
    DISK_FULL, PROTOCOL_VERSION, ShutdownState, client_session::connect_until, daemon_socket_path,
};

const DAEMON_READY_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a daemon launched here may take while it lives. That it ended is
/// noticed at once, so this only bounds one that never serves. The first start
/// on a computer creates every store and writes each through to the disk,
/// which has taken 30 seconds on a busy one.
pub(crate) const LAUNCHED_DAEMON_TIMEOUT: Duration = Duration::from_secs(120);
const DAEMON_READY_POLL_INTERVAL: Duration = Duration::from_millis(25);
/// How long a listener that closes connections unanswered is looked at again.
/// A killed daemon's descriptors close within moments of each other.
#[cfg(not(test))]
const DAEMON_LEAVING_TIMEOUT: Duration = crate::control::TAKEOVER;
#[cfg(test)]
const DAEMON_LEAVING_TIMEOUT: Duration = Duration::from_secs(1);
/// How long an explicit start waits for the previous daemon to finish
/// stopping, as long as the CLI waits for a stop it asked for.
const DAEMON_STOPPING_TIMEOUT: Duration = Duration::from_secs(30);
const DAEMON_STOPPING_POLL_INTERVAL: Duration = Duration::from_millis(500);
/// How long nothing starts another daemon by itself after one ended because a
/// newer version saved what it opens. Open windows ask every two seconds, and
/// only a newer version or an older store changes the answer.
const NEWER_STORE_PAUSE: Duration = Duration::from_secs(60);
/// How long the chats a window brings back start no daemon after a start
/// failed: as long as they go on asking for it by themselves.
const RESTORE_START_PAUSE: Duration = Duration::from_secs(60);

/// Why the daemon couldn't be started or reached. Apps show this text to the
/// person, so a variant they can meet leads with what happened and what to do,
/// and keeps the technical report in brackets after it.
#[derive(Debug, Error)]
pub enum HostedTerminalStartError {
    #[error("the expected cagents daemon proof is incomplete")]
    InvalidProof,
    #[error(
        "The background service is still stopping, so a new one couldn't start. It's waiting for its chats and terminals to close. See how it's going with `cagents daemon status`, then try again."
    )]
    StillStopping,
    #[error(
        "The background service couldn't finish stopping, so a new one couldn't start. Run `cagents daemon stop` to try stopping it again, then `cagents daemon start`."
    )]
    StopBlocked,
    #[error(
        "Cagents couldn't find where its background service listens. Restart Cagents. (could not locate the daemon socket: {0})"
    )]
    SocketPath(#[source] io::Error),
    #[error(
        "This computer is too busy to open another terminal. Close some programs, then try again. (could not start the terminal client: {0})"
    )]
    Worker(#[source] io::Error),
    #[error(
        "Cagents couldn't find its own program. Restart Cagents. (could not locate the running binary: {0})"
    )]
    CurrentExecutable(#[source] io::Error),
    #[error(
        "Part of Cagents is missing from this computer. Install Cagents again. (cagentsd does not exist at {0})"
    )]
    HostBinaryMissing(PathBuf),
    #[error(transparent)]
    EditorInstallation(io::Error),
    #[error(
        "This computer is too busy to start Cagents' background service. Close some programs, then try again. (could not start a thread to supervise cagentsd: {0})"
    )]
    ReaperThread(#[source] io::Error),
    #[error(
        "Cagents couldn't start its background service. Try again. (could not launch cagentsd at {path}: {source})"
    )]
    LaunchHost {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error(
        "Cagents' background service is taking too long to start. Try again in a moment. (the daemon did not become ready at {path} within {timeout:?})"
    )]
    HostReadyTimeout { path: PathBuf, timeout: Duration },
    #[error("Cagents couldn't start its background service. Try again. ({0})")]
    HostStartup(String),
    #[error("Cagents is updating. Try again in a moment.")]
    UpdateInProgress(#[source] crate::instance::UpdateInProgress),
    #[error("Cagents couldn't connect to its background service. Try again in a moment. ({0})")]
    HostProtocol(#[source] crate::control::ControlError),
    #[error(
        "This Cagents is another version than its background service, maybe because it is being updated. Try again in a moment. If that doesn't help, open the window again, or run the command in a new terminal. (the running daemon uses protocol {actual}; this program expects {PROTOCOL_VERSION})"
    )]
    HostIncompatible { actual: u16 },
    /// A package manager put this version over the running one, and the switch
    /// to it couldn't be finished. The text says why.
    #[error("{0}")]
    PackageUpgrade(String),
    #[error(
        "Cagents' background service stopped while it was starting. Try again. (the daemon exited before becoming ready at {path}: {status})"
    )]
    HostExited { path: PathBuf, status: ExitStatus },
    /// The daemon ended while it started, on a disk with no room for what it
    /// writes then.
    #[error("Cagents couldn't start its background service. {DISK_FULL}")]
    DiskFull,
    /// The daemon refuses projects and chats that only a newer release can use.
    /// Trying again meets the same refusal.
    #[error(
        "A newer version of cagents saved your projects and chats, and this version can't open them. Nothing was changed. Install the latest version of cagents, then open it again."
    )]
    NewerStore,
    /// The daemon refuses a checkpoint an update left partway, whose replay
    /// could start a second program on a conversation. Trying again meets the
    /// same refusal.
    #[error(
        "An update was interrupted while it was reopening your chats, so the background service can't start. Your chats are kept. To set the update aside, close Cagents and open it again. Or run `{} daemon abandon-upgrade --yes` in a terminal, then open Cagents. Both first look for agents that were left running in your chats, and change nothing if they find one. You find your chats under Resume chat.",
        crate::upgrade::this_command()
    )]
    UpdateInterrupted,
    /// The daemon refuses a checkpoint of another boot that another computer
    /// saved, or that it can't show to be this computer's and can't replay.
    /// Trying again meets the same refusal.
    #[error(
        "The background service can't start. An update of Cagents hadn't finished when this computer restarted, or another computer that uses the same data is still updating. Cagents can't tell which. Your chats are kept. To set the update aside, first make sure that no other computer that uses this data is running or updating Cagents. Then run `{} daemon abandon-upgrade --yes` in a terminal and open Cagents again. You find your chats under Resume chat.",
        crate::upgrade::this_command()
    )]
    UpdateFromAnotherBoot,
    /// A daemon in another runtime directory serves this instance's data.
    #[error("{0}")]
    StateServedElsewhere(#[source] crate::instance::state_claim::StateInUse),
    #[error(
        "Cagents can't reach its background service. Try again in a moment. (could not connect to the daemon socket at {path}: {source})"
    )]
    HostSocket {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    /// A direct connection to a remote daemon failed, including transport
    /// loss during an existing-only handshake. Its own words are the caller's.
    #[error(transparent)]
    Connect(crate::control::ControlError),
}

impl HostedTerminalStartError {
    /// Whether connecting to or waiting for the daemon failed because the
    /// transport dropped, timed out, or the daemon is stopping or updating.
    pub fn is_transport_loss(&self) -> bool {
        match self {
            Self::Connect(error) | Self::HostProtocol(error) => error.is_transport_loss(),
            Self::SocketPath(_)
            | Self::HostSocket { .. }
            | Self::StillStopping
            | Self::UpdateInProgress(_)
            | Self::HostReadyTimeout { .. }
            | Self::HostExited { .. } => true,
            Self::InvalidProof
            | Self::StopBlocked
            | Self::Worker(_)
            | Self::CurrentExecutable(_)
            | Self::HostBinaryMissing(_)
            | Self::EditorInstallation(_)
            | Self::ReaperThread(_)
            | Self::LaunchHost { .. }
            | Self::HostStartup(_)
            | Self::HostIncompatible { .. }
            | Self::PackageUpgrade(_)
            | Self::DiskFull
            | Self::NewerStore
            | Self::UpdateInterrupted
            | Self::UpdateFromAnotherBoot
            | Self::StateServedElsewhere(_) => false,
        }
    }
}

/// A daemon proven ready by the handshake of the connection it hands over.
#[derive(Debug)]
pub struct ReadyDaemon {
    pub socket: PathBuf,
    pub client: crate::control::ControlClient,
}

/// Returns the per-user daemon socket, starting the installation's selected
/// `cagentsd` if necessary, or outside an installation the one beside this
/// program.
///
/// Startup has a bounded base allowance, extended per session for upgrade
/// restoration. The same allowance bounds authentication to a daemon started
/// by this call or another launcher. On systemd hosts the daemon runs in its own
/// user scope, keeping UI cgroup shutdown and memory-pressure kills away from
/// hosted sessions. Other hosts retain the detached process-group fallback.
pub fn ensure_daemon_ready() -> Result<PathBuf, HostedTerminalStartError> {
    ensure_daemon_ready_for(crate::notifications::Application::Cagents)
}

/// [`ensure_daemon_ready`] for a caller that goes on to talk to the daemon:
/// the connection that proved it ready is the one returned, so the caller
/// doesn't connect and handshake again.
pub fn connect_ready_daemon() -> Result<ReadyDaemon, HostedTerminalStartError> {
    connect_ready_daemon_for(crate::notifications::Application::Cagents)
}

/// Starts the daemon because a person asked for it. A daemon that is still
/// stopping keeps its listener and answers, but takes no work, so it isn't
/// the one they asked for: wait for it to end and start the next. Background
/// callers use [`ensure_daemon_ready`], which never waits for a stop.
pub fn start_daemon() -> Result<PathBuf, HostedTerminalStartError> {
    if crate::device::registry().primary().is_remote() {
        return ensure_daemon_ready();
    }
    start_past_stopping_daemon(
        DAEMON_STOPPING_TIMEOUT,
        DAEMON_STOPPING_POLL_INTERVAL,
        || {
            let ReadyDaemon { socket, mut client } = connect_ready_daemon()?;
            Ok(match client.daemon_status() {
                Ok(status) => Reached::Serving(socket, status.shutdown),
                Err(error) if error.is_connection_closed() => Reached::Ended,
                // The handshake proved it ready. Only its status is unknown.
                Err(error) => {
                    tracing::warn!(target: "cagents::terminal::hosted", %error, "could not read whether the daemon is stopping");
                    Reached::Serving(socket, None)
                }
            })
        },
    )
}

/// What an explicit start found once a daemon answered.
enum Reached {
    Serving(PathBuf, Option<ShutdownState>),
    /// It ended before saying whether it was stopping.
    Ended,
}

fn start_past_stopping_daemon(
    timeout: Duration,
    poll_interval: Duration,
    mut reach: impl FnMut() -> Result<Reached, HostedTerminalStartError>,
) -> Result<PathBuf, HostedTerminalStartError> {
    let started = Instant::now();
    loop {
        match reach()? {
            Reached::Serving(socket, None | Some(ShutdownState::Running)) => return Ok(socket),
            Reached::Serving(_, Some(ShutdownState::CleanupFailed { .. })) => {
                return Err(HostedTerminalStartError::StopBlocked);
            }
            Reached::Serving(_, Some(ShutdownState::Draining)) | Reached::Ended => {}
        }
        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Err(HostedTerminalStartError::StillStopping);
        }
        thread::sleep(poll_interval.min(remaining));
    }
}

pub fn existing_daemon_socket_path() -> io::Result<PathBuf> {
    match crate::device::existing_socket_path()? {
        Some(socket) => Ok(socket),
        None => daemon_socket_path(),
    }
}

pub fn ensure_daemon_ready_for(
    application: crate::notifications::Application,
) -> Result<PathBuf, HostedTerminalStartError> {
    ensure_daemon_ready_on(crate::device::registry().primary(), application)
}

/// [`ensure_daemon_ready_for`] on the daemon at `endpoint`.
pub fn ensure_daemon_ready_on(
    endpoint: crate::device::DeviceEndpoint,
    application: crate::notifications::Application,
) -> Result<PathBuf, HostedTerminalStartError> {
    prove_daemon_ready(endpoint, application).map(|(socket, _)| socket)
}

/// [`connect_ready_daemon`] on behalf of `application`.
pub fn connect_ready_daemon_for(
    application: crate::notifications::Application,
) -> Result<ReadyDaemon, HostedTerminalStartError> {
    connect_ready_daemon_at(crate::device::registry().primary(), application)
}

/// [`connect_ready_daemon_for`] on the daemon at `endpoint`.
pub fn connect_ready_daemon_at(
    endpoint: crate::device::DeviceEndpoint,
    application: crate::notifications::Application,
) -> Result<ReadyDaemon, HostedTerminalStartError> {
    let (socket, client) = prove_daemon_ready(endpoint, application)?;
    let client = match client {
        Some(client) => client,
        // Nothing proved a remote device's daemon ready, so this connection
        // is the first to reach it.
        None => crate::control::ControlClient::connect(&socket)
            .map_err(HostedTerminalStartError::Connect)?,
    };
    Ok(ReadyDaemon { socket, client })
}

/// The daemon socket and, unless the daemon is a remote device's whose
/// readiness this process doesn't prove, the connection that proved it ready.
fn prove_daemon_ready(
    endpoint: crate::device::DeviceEndpoint,
    application: crate::notifications::Application,
) -> Result<(PathBuf, Option<crate::control::ControlClient>), HostedTerminalStartError> {
    let socket = endpoint
        .socket_path()
        .map_err(HostedTerminalStartError::SocketPath)?;
    if crate::instance::window_restore_policy()
        == crate::instance::WindowRestorePolicy::ExistingOnly
    {
        // Background readers and model publishers share this boundary. A
        // recovery window cannot turn an ordinary reconnect into a new daemon.
        let client = crate::control::ControlClient::connect(&socket)
            .map_err(|error| existing_daemon_error(error, endpoint.is_remote()))?;
        return Ok((socket, Some(client)));
    }
    if endpoint.is_remote() {
        return Ok((socket, None));
    }
    let client = ensure_daemon_ready_at(&socket, application, Some(&NEWER_STORE))?;
    Ok((socket, Some(client)))
}

/// When a daemon this process started last ended because a newer version saved
/// what it opens.
struct NewerStorePause(Mutex<Option<Instant>>);

/// Shared by every start that nobody asked for.
static NEWER_STORE: NewerStorePause = NewerStorePause(Mutex::new(None));

impl NewerStorePause {
    fn allow(&self) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// What `launch` returns, unless a launch within [`NEWER_STORE_PAUSE`] of
    /// `now` already ended for that reason.
    fn launch<T>(
        &self,
        now: Instant,
        launch: impl FnOnce() -> Result<T, HostedTerminalStartError>,
    ) -> Result<T, HostedTerminalStartError> {
        let ended = || self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let last = *ended();
        if last.is_some_and(|last| now.saturating_duration_since(last) < NEWER_STORE_PAUSE) {
            return Err(HostedTerminalStartError::NewerStore);
        }
        launch().inspect_err(|error| {
            if matches!(error, HostedTerminalStartError::NewerStore) {
                *ended() = Some(Instant::now());
            }
        })
    }
}

/// [`connect_ready_daemon`] for provider activation requested by a person,
/// after an attach-only recovery. Its transport is separate from the
/// window's automatic read-only readers.
pub fn connect_ready_daemon_for_explicit_action() -> Result<ReadyDaemon, HostedTerminalStartError> {
    connect_ready_daemon_for_explicit_action_at(crate::device::registry().primary())
}

/// [`connect_ready_daemon_for_explicit_action`] on the daemon at `endpoint`.
pub fn connect_ready_daemon_for_explicit_action_at(
    endpoint: crate::device::DeviceEndpoint,
) -> Result<ReadyDaemon, HostedTerminalStartError> {
    let socket = endpoint
        .socket_path_for_explicit_action()
        .map_err(HostedTerminalStartError::SocketPath)?;
    if endpoint.is_remote() {
        // Nothing proves a device's daemon ready, so this connection is the
        // first to reach it.
        let client = crate::control::ControlClient::connect(&socket)
            .map_err(HostedTerminalStartError::Connect)?;
        return Ok(ReadyDaemon { socket, client });
    }
    let client = ensure_daemon_ready_at(&socket, crate::notifications::Application::Cagents, None)?;
    Ok(ReadyDaemon { socket, client })
}

/// [`connect_ready_daemon_at`] for a chat that a window brings back by itself.
/// All of its chats share one start of this computer's daemon: whichever comes
/// first makes it while the others wait for what it comes to, and none starts
/// another for [`RESTORE_START_PAUSE`] after one failed. Each still connects to
/// a daemon that something else started.
pub fn connect_ready_daemon_for_restore_at(
    endpoint: crate::device::DeviceEndpoint,
) -> Result<ReadyDaemon, Arc<HostedTerminalStartError>> {
    if endpoint.is_remote() {
        return connect_ready_daemon_for_explicit_action_at(endpoint).map_err(Arc::new);
    }
    let socket = endpoint
        .socket_path_for_explicit_action()
        .map_err(HostedTerminalStartError::SocketPath)?;
    let client = RESTORE_START.connect(
        || connect_remaining_daemon(&socket),
        || {
            ensure_daemon_ready_at(
                &socket,
                crate::notifications::Application::Cagents,
                Some(&NEWER_STORE),
            )
        },
    )?;
    Ok(ReadyDaemon { socket, client })
}

/// A person pressed Retry or Reconnect, or sent a message: what an earlier start
/// failed for may be over, so the next one is made afresh. Everything they do to
/// bring a chat back calls this first.
pub fn allow_restore_start() {
    RESTORE_START.allow();
    NEWER_STORE.allow();
}

static RESTORE_START: RestoreStart = RestoreStart::new();

/// The start of the daemon that a window's chats share as they come back.
struct RestoreStart {
    /// Held while one of them starts it.
    starting: Mutex<()>,
    /// When the last start failed, and why.
    failed: Mutex<Option<(Instant, Arc<HostedTerminalStartError>)>>,
}

impl RestoreStart {
    const fn new() -> Self {
        Self {
            starting: Mutex::new(()),
            failed: Mutex::new(None),
        }
    }

    fn allow(&self) {
        *self.failed.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// What `running` connects to, or else `start`, which only one caller makes
    /// at a time and none within [`RESTORE_START_PAUSE`] of one that failed.
    fn connect<T>(
        &self,
        running: impl Fn() -> Result<Option<T>, HostedTerminalStartError>,
        start: impl FnOnce() -> Result<T, HostedTerminalStartError>,
    ) -> Result<T, Arc<HostedTerminalStartError>> {
        match running() {
            Ok(Some(client)) => return Ok(client),
            // `start` finishes a package's upgrade over an older daemon.
            Ok(None) | Err(HostedTerminalStartError::HostIncompatible { .. }) => {}
            Err(error) => return Err(error.into()),
        }
        let _starting = self.starting.lock().unwrap_or_else(PoisonError::into_inner);
        let failed = || self.failed.lock().unwrap_or_else(PoisonError::into_inner);
        let last = failed().clone();
        if let Some((at, reason)) = last
            && at.elapsed() < RESTORE_START_PAUSE
        {
            return running()?.ok_or(reason);
        }
        start().map_err(|error| {
            let error = Arc::new(error);
            // An update that is under way brings the daemon back itself, and
            // nothing was started.
            if !matches!(*error, HostedTerminalStartError::UpdateInProgress(_)) {
                *failed() = Some((Instant::now(), Arc::clone(&error)));
            }
            error
        })
    }
}

/// Proves the daemon at `socket` ready, starting it if nothing listens there,
/// and returns the connection whose handshake proved it. A start nobody asked
/// for waits out `pause`.
fn ensure_daemon_ready_at(
    socket: &Path,
    application: crate::notifications::Application,
    pause: Option<&NewerStorePause>,
) -> Result<crate::control::ControlClient, HostedTerminalStartError> {
    let reached = match connect_remaining_daemon(socket) {
        Ok(None) | Err(HostedTerminalStartError::HostIncompatible { .. })
            if finished_package_upgrade(socket)? =>
        {
            connect_remaining_daemon(socket)
        }
        reached => reached,
    };
    match reached {
        Ok(Some(client)) => return Ok(client),
        Ok(None) => {}
        Err(error) => {
            if application == crate::notifications::Application::Ceditor
                && matches!(error, HostedTerminalStartError::HostIncompatible { .. })
            {
                let executable = crate::process::current_executable()
                    .map_err(HostedTerminalStartError::CurrentExecutable)?;
                validate_editor_daemon_installation(&executable)?;
            }
            return Err(error);
        }
    }

    refuse_update_launch(socket)?;

    let current_exe = crate::process::current_executable()
        .map_err(HostedTerminalStartError::CurrentExecutable)?;
    if application == crate::notifications::Application::Ceditor {
        validate_editor_daemon_installation(&current_exe)?;
    }
    // User scopes execute the command locally and preserve explicitly
    // forwarded descriptors, including both update admission and inventory.
    // Recovery authority belongs to the verified daemon itself. A scope
    // launcher must never receive or relay its receipt and continuous fences.
    let recovery = crate::upgrade::recovery::has_inherited_receipt()
        .map_err(|error| HostedTerminalStartError::HostStartup(error.to_string()))?;
    let scoped = systemd_user_manager_available() && !recovery;
    let ordered = recovery || start_is_ordered()?;
    let inherited_replaced = (!ordered)
        .then(|| std::env::var(crate::install::REPLACED_CURRENT_ENV).ok())
        .flatten();
    let daemons = if ordered {
        vec![daemon_beside(&current_exe)?]
    } else {
        startable_daemons(&current_exe)?
    };
    #[cfg(target_os = "macos")]
    let allowance = crate::upgrade::handoff::startup_timeout_for(&daemons[0]);
    #[cfg(not(target_os = "macos"))]
    let allowance = crate::upgrade::handoff::startup_timeout();
    let allowance = allowance.map_err(HostedTerminalStartError::HostStartup)?;
    if let Some(client) = outwait_lease_holder(socket, allowance)? {
        return Ok(client);
    }
    // A daemon started here would refuse to serve data that a daemon in
    // another runtime directory already serves, and exit with its reason on
    // a standard error nobody reads. Say why before starting it, and again if
    // it exits for that reason after all.
    refuse_state_served_elsewhere(socket)?;
    let launch = || {
        let mut tried_any = false;
        start_first_that_runs(&daemons, |daemon| {
            let failed_earlier = std::mem::replace(&mut tried_any, true);
            let replaced_current = (!ordered)
                .then(|| {
                    replaced_current_for(
                        &current_exe,
                        daemon,
                        failed_earlier,
                        inherited_replaced.as_deref(),
                    )
                })
                .flatten();
            #[cfg(target_os = "macos")]
            let timeout = crate::upgrade::handoff::startup_timeout_for(daemon);
            #[cfg(not(target_os = "macos"))]
            let timeout = crate::upgrade::handoff::startup_timeout();
            let timeout = timeout.map_err(HostedTerminalStartError::HostStartup)?;
            let timeout = launched_daemon_timeout(timeout, start_can_go_back(&current_exe)?);
            start_and_verify_daemon_at(socket, timeout, daemon, scoped, |scoped| {
                spawn_daemon(daemon, application, scoped, replaced_current.as_deref())
            })
        })
        // However the start failed, as a daemon that exited or, under a service
        // manager, one that never became ready.
        .or_else(|error| {
            refuse_state_served_elsewhere(socket).inspect_err(|_| {
                tracing::warn!(target: "cagents::terminal::hosted",%error, "the daemon did not start; another one serves this data");
            })?;
            // Setting an interrupted update aside makes no room, so a full disk is
            // said first.
            let error = name_full_disk(name_newer_store(error), crate::instance::data_disk_is_full);
            Err(name_interrupted_update(error, || {
                // An update still at work recovers from this on its own.
                if launch_is_updating(socket).map_err(|error| error.to_string())? {
                    return Ok(None);
                }
                match crate::upgrade::handoff::Store::observe_existing()? {
                    Some(store) => update_in_the_way(&store),
                    None => Ok(None),
                }
            }))
        })
    };
    match pause {
        Some(pause) => pause.launch(Instant::now(), launch),
        None => launch(),
    }
}

/// Whether an installer or an updater runs this program to start the daemon
/// beside it. That one need not be selected yet, and whoever ordered it judges
/// how the start went.
fn start_is_ordered() -> Result<bool, HostedTerminalStartError> {
    Ok(start_is_an_updates()?
        || std::env::var_os(crate::install_guard::INSTALL_CANDIDATE_DAEMON_ENV).is_some())
}

/// Whether an installer or an update runs this program, under its own fence.
fn start_is_an_updates() -> Result<bool, HostedTerminalStartError> {
    let leased = crate::daemon::lease_handoff::has_inherited_lease()
        .map_err(|error| HostedTerminalStartError::HostStartup(error.to_string()))?;
    Ok(leased || crate::instance::has_inherited_fence())
}

/// Whether an update goes back to another version when this program's daemon
/// doesn't serve in time. A first installation has none to go back to.
fn start_can_go_back(current_exe: &Path) -> Result<bool, HostedTerminalStartError> {
    Ok(start_is_an_updates()? && has_a_way_back(current_exe))
}

fn has_a_way_back(current_exe: &Path) -> bool {
    crate::install::Install::of(current_exe)
        .and_then(|(installation, asking)| installation.before(&asking))
        // Whoever holds the fence knows more than an installation that can't
        // be read.
        .map_or(true, |before| before.is_some())
}

/// The time a daemon launched here has to serve, given what it has to
/// restore. An update that can go back keeps to that, as nothing serves until
/// it has.
fn launched_daemon_timeout(restoring: Duration, can_go_back: bool) -> Duration {
    if can_go_back {
        restoring
    } else {
        restoring.max(LAUNCHED_DAEMON_TIMEOUT)
    }
}

/// The daemons that may start here, best first: the installation's selected
/// version, the one before it, and the one beside the program that asks, which
/// can be older than both, such as a window from before an update. Outside an
/// installation there is only the last.
fn startable_daemons(current_exe: &Path) -> Result<Vec<PathBuf>, HostedTerminalStartError> {
    let mut daemons = installed_daemons(current_exe).unwrap_or_else(|error| {
        if !matches!(error, crate::install::Error::NotInstalled) {
            tracing::warn!(target: "cagents::terminal::hosted",%error, "could not read which version starts; starting the one of this program");
        }
        Vec::new()
    });
    daemons.retain(|daemon| has_content(daemon));
    match daemon_beside(current_exe) {
        Ok(own) if !daemons.contains(&own) => daemons.push(own),
        Err(error) if daemons.is_empty() => return Err(error),
        _ => {}
    }
    Ok(daemons)
}

fn installed_daemons(current_exe: &Path) -> crate::install::Result<Vec<PathBuf>> {
    let (installation, asking) = crate::install::Install::of(current_exe)?;
    // The program that asks goes on to talk to the daemon it starts, so a
    // version it shares no protocol with is no use to it. An old window that is
    // still open after such an update keeps to its own version, as it does
    // while the selected one waits for it to close. A version from before they
    // said what they speak counts as one that shares none.
    let shares_a_daemon = |version: &crate::install::Tree| {
        version.name() == asking.name()
            || version
                .protocols()
                .is_some_and(|theirs| crate::terminal_ipc::shares_a_protocol(&theirs))
                && !crate::install_guard::waits_for_older_windows(version.root())
    };
    let selected = installation.current();
    if selected
        .as_ref()
        .is_ok_and(|selected| !shares_a_daemon(selected))
    {
        return Ok(Vec::new());
    }
    let before = installation
        .previous()
        .unwrap_or_else(|error| {
            tracing::warn!(target: "cagents::terminal::hosted",%error, "could not read which version was here before");
            None
        })
        .filter(shares_a_daemon);
    let daemon = |version: crate::install::Tree| version.program("cagentsd");
    let inherited_replaced = std::env::var(crate::install::REPLACED_CURRENT_ENV).ok();
    match (selected, before) {
        (Ok(selected), Some(before)) if inherited_replaced.as_deref() == Some(selected.name()) => {
            Ok(vec![daemon(before)])
        }
        (Ok(selected), before) => Ok(std::iter::once(selected)
            .chain(before)
            .map(daemon)
            .collect()),
        // Its folder is gone or can't be read.
        (Err(_), Some(before)) => Ok(vec![daemon(before)]),
        (Err(error), None) => Err(error),
    }
}

/// The broken `current` folder name when `daemon` is `previous` being started
/// in place of a `current` that could not run at all.
fn replaced_current_for(
    current_exe: &Path,
    daemon: &Path,
    failed_earlier: bool,
    inherited_replaced: Option<&str>,
) -> Option<String> {
    let (installation, _) = crate::install::Install::of(current_exe).ok()?;
    let previous = installation.previous().ok()??;
    if daemon != previous.program("cagentsd") {
        return None;
    }
    match installation.current() {
        Ok(selected) => {
            if selected.name() == previous.name() {
                return None;
            }
            let selected_cannot_run = failed_earlier
                || !has_content(&selected.program("cagentsd"))
                || inherited_replaced == Some(selected.name());
            selected_cannot_run.then(|| selected.name().to_owned())
        }
        Err(_) => {
            let target = std::fs::read_link(installation.prefix().join("current")).ok()?;
            let name = target.strip_prefix("versions").ok()?.to_str()?;
            (!name.is_empty() && !name.contains('/') && name != previous.name())
                .then(|| name.to_owned())
        }
    }
}

/// Whether there is a program at `path`. A computer that lost power while it
/// was written can leave an empty file.
fn has_content(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|file| file.is_file() && file.len() > 0)
}

fn daemon_beside(current_exe: &Path) -> Result<PathBuf, HostedTerminalStartError> {
    let daemon = crate::companion::Product::Daemon
        .beside(current_exe)
        .map_err(|_| HostedTerminalStartError::HostBinaryMissing(current_exe.to_owned()))?;
    if !daemon.is_file() {
        return Err(HostedTerminalStartError::HostBinaryMissing(daemon));
    }
    Ok(daemon)
}

/// Starts the first of `daemons`, and the next one only if that can't run here
/// at all. Any other end is an answer, which another version doesn't change.
fn start_first_that_runs<T>(
    daemons: &[PathBuf],
    mut start: impl FnMut(&Path) -> Result<T, HostedTerminalStartError>,
) -> Result<T, HostedTerminalStartError> {
    let (last, earlier) = daemons.split_last().expect("there is a daemon to start");
    for daemon in earlier {
        match start(daemon) {
            Err(error) if could_not_run(&error) => {
                tracing::warn!(target: "cagents::terminal::hosted",%error, daemon = %daemon.display(), "this version can't run here; starting the one before it");
            }
            started => return started,
        }
    }
    start(last)
}

fn could_not_run(error: &HostedTerminalStartError) -> bool {
    match error {
        HostedTerminalStartError::HostExited { status, .. } => crate::install::cannot_run(*status),
        // What a shell in between would answer with 126 or 127.
        HostedTerminalStartError::LaunchHost { source, .. } => matches!(
            source.raw_os_error(),
            Some(libc::ENOENT | libc::EACCES | libc::ENOEXEC)
        ),
        _ => false,
    }
}

/// Whether this version's daemon just took the place of the one at `socket`,
/// which a package manager left running when it put this version over that
/// one's.
fn finished_package_upgrade(socket: &Path) -> Result<bool, HostedTerminalStartError> {
    if !super::ipc::local_daemon_socket_path().is_ok_and(|own| own == socket) {
        return Ok(false);
    }
    crate::update::finish_package_upgrade()
        .map_err(|error| HostedTerminalStartError::PackageUpgrade(error.to_string()))
}

/// What `reach` returns once no update is in its way. One that replaces the
/// daemon at once is over in a moment; one that takes longer than a takeover
/// may is what the caller hears about.
pub fn past_update<T>(
    mut reach: impl FnMut() -> Result<T, HostedTerminalStartError>,
) -> Result<T, HostedTerminalStartError> {
    let deadline = Instant::now() + crate::control::takeover_time();
    loop {
        match reach() {
            Err(HostedTerminalStartError::UpdateInProgress(_)) if Instant::now() < deadline => {
                thread::sleep(DAEMON_READY_POLL_INTERVAL);
            }
            reached => return reached,
        }
    }
}

fn update_in_the_way(
    store: &crate::upgrade::handoff::Store,
) -> Result<Option<HostedTerminalStartError>, String> {
    if store.interrupted_update()?.is_some() {
        return Ok(Some(HostedTerminalStartError::UpdateInterrupted));
    }
    Ok(store
        .update_from_another_boot()?
        .map(|_| HostedTerminalStartError::UpdateFromAnotherBoot))
}

/// A daemon that refuses an interrupted update's checkpoint ends with its
/// reason on a standard error nobody reads. One that is only slow may still be
/// restoring that checkpoint, so running out of time says nothing.
fn name_interrupted_update(
    error: HostedTerminalStartError,
    interrupted: impl FnOnce() -> Result<Option<HostedTerminalStartError>, String>,
) -> HostedTerminalStartError {
    if !ended_while_starting(&error) {
        return error;
    }
    match interrupted() {
        Ok(Some(named)) => {
            tracing::warn!(target: "cagents::terminal::hosted",%error, "the daemon did not start; an interrupted update's checkpoint is in the way");
            named
        }
        Ok(None) => error,
        Err(unread) => {
            tracing::warn!(target: "cagents::terminal::hosted",%unread, "could not read whether an update was interrupted");
            error
        }
    }
}

/// Whether the daemon ended while it started, rather than being slow or never
/// launched.
fn ended_while_starting(error: &HostedTerminalStartError) -> bool {
    match error {
        HostedTerminalStartError::HostExited { .. } => true,
        HostedTerminalStartError::HostProtocol(error) => error.is_connection_closed(),
        _ => false,
    }
}

fn name_newer_store(error: HostedTerminalStartError) -> HostedTerminalStartError {
    match &error {
        HostedTerminalStartError::HostExited { status, .. }
            if status.code() == Some(i32::from(crate::daemon::NEWER_STORE_EXIT)) =>
        {
            tracing::warn!(target: "cagents::terminal::hosted",%error, "the daemon did not start; a newer version saved what it opens");
            HostedTerminalStartError::NewerStore
        }
        _ => error,
    }
}

/// A daemon with no room for what it writes ends with its reason on a standard
/// error nobody reads.
fn name_full_disk(
    error: HostedTerminalStartError,
    is_full: impl FnOnce() -> bool,
) -> HostedTerminalStartError {
    if !ended_while_starting(&error) || !is_full() {
        return error;
    }
    tracing::warn!(target: "cagents::terminal::hosted",%error, "the daemon did not start; the disk is full");
    HostedTerminalStartError::DiskFull
}

fn refuse_state_served_elsewhere(socket: &Path) -> Result<(), HostedTerminalStartError> {
    match crate::instance::state_claim::daemon_served_elsewhere(
        &socket.with_file_name("cagentsd.lock"),
    ) {
        Ok(None) => Ok(()),
        Ok(Some(refusal)) => Err(HostedTerminalStartError::StateServedElsewhere(refusal)),
        // The daemon decides for itself; a claim this cannot read only loses
        // the explanation.
        Err(error) => {
            tracing::warn!(target: "cagents::terminal::hosted",%error, "could not read which daemon serves this instance's data");
            Ok(())
        }
    }
}

/// [`connect_existing_daemon`], unless that daemon is just ending. Its socket
/// can still take a connection, which then closes unanswered. That daemon is
/// not there to join, so the caller may start the next one.
fn connect_remaining_daemon(
    socket: &Path,
) -> Result<Option<crate::control::ControlClient>, HostedTerminalStartError> {
    let mut leaving_since = None;
    loop {
        match connect_existing_daemon(socket, Instant::now()) {
            Err(HostedTerminalStartError::HostProtocol(error))
                if error.is_connection_closed()
                    && leaving_since.get_or_insert_with(Instant::now).elapsed()
                        < DAEMON_LEAVING_TIMEOUT =>
            {
                thread::sleep(DAEMON_READY_POLL_INTERVAL);
            }
            result => return result,
        }
    }
}

/// The daemon that holds the lease without listening, once it answers: it is
/// about to serve. `None` once the lease is free, as when that daemon was
/// ending. One started while another holds the lease could only exit.
fn outwait_lease_holder(
    socket: &Path,
    timeout: Duration,
) -> Result<Option<crate::control::ControlClient>, HostedTerminalStartError> {
    let deadline = Instant::now() + timeout;
    let mut pauses = crate::control::Pauses::begin();
    while another_daemon_holds_lease(socket)? {
        if let Some(client) = connect_remaining_daemon(socket)? {
            return Ok(Some(client));
        }
        refuse_update_launch(socket)?;
        if Instant::now() >= deadline {
            return Err(HostedTerminalStartError::HostReadyTimeout {
                path: socket.to_owned(),
                timeout,
            });
        }
        pauses.pause(deadline);
    }
    Ok(None)
}

/// A bound listener may still be restoring. A full backlog and a slow hello
/// both draw from the same restoration allowance counted from connect start.
fn connect_existing_daemon(
    socket: &Path,
    started: Instant,
) -> Result<Option<crate::control::ControlClient>, HostedTerminalStartError> {
    // A restore may consume the checkpoint before the dial or hello completes.
    let mut inventory = StartupInventory::capture().ok();
    let mut dial = connect_until(socket, started + DAEMON_READY_TIMEOUT, || false);
    let mut extended_deadline = None;
    let extend = dial
        .as_ref()
        .is_err_and(|error| error.kind() == io::ErrorKind::TimedOut);
    #[cfg(target_os = "macos")]
    let selected = if dial.as_ref().is_err_and(|error| {
        matches!(
            error.kind(),
            io::ErrorKind::ConnectionRefused | io::ErrorKind::TimedOut
        )
    }) {
        crate::update::selected_listener_startup(socket, None)
    } else {
        None
    };
    #[cfg(target_os = "macos")]
    let extend = extend || selected.is_some();
    if extend {
        refuse_update_launch(socket)?;
        let deadline = startup_restore_deadline(started, inventory.take());
        #[cfg(not(target_os = "macos"))]
        let result = connect_until(socket, deadline, || false);
        #[cfg(target_os = "macos")]
        let (deadline, result) = match selected {
            Some((owner, allowance)) => {
                let deadline = deadline + allowance;
                (deadline, connect_until_with_owner(socket, deadline, &owner))
            }
            None => (deadline, connect_until(socket, deadline, || false)),
        };
        dial = result;
        if dial
            .as_ref()
            .is_err_and(|error| error.kind() == io::ErrorKind::TimedOut)
        {
            refuse_update_launch(socket)?;
        }
        extended_deadline = Some(deadline);
    }
    match dial {
        Ok(stream) => {
            #[cfg(target_os = "macos")]
            let allowance = startup_allowance_for_stream(socket, &stream);
            #[cfg(not(target_os = "macos"))]
            let allowance = || Duration::ZERO;
            verify_startup_stream(socket, stream, |stream| match extended_deadline {
                Some(deadline) => crate::control::ControlClient::from_stream_with_startup_budget(
                    stream,
                    deadline.max(started + STARTUP_BASE + allowance()),
                ),
                None => {
                    startup_hello_with_allowance(stream, started, started, inventory, allowance)
                }
            })
            .map(Some)
        }
        Err(error)
            if matches!(
                error.kind(),
                // `Interrupted`: the owner this waited for has ended.
                io::ErrorKind::NotFound
                    | io::ErrorKind::ConnectionRefused
                    | io::ErrorKind::Interrupted
            ) =>
        {
            Ok(None)
        }
        Err(source) => Err(HostedTerminalStartError::HostSocket {
            path: socket.to_owned(),
            source,
        }),
    }
}

fn startup_restore_deadline(started: Instant, inventory: Option<StartupInventory>) -> Instant {
    started
        + inventory
            .and_then(|inventory| inventory.timeout().ok())
            .unwrap_or(STARTUP_BASE)
}

#[cfg(target_os = "macos")]
fn startup_allowance_for_stream<'a>(
    socket: &'a Path,
    stream: &UnixStream,
) -> impl FnOnce() -> Duration + use<'a> {
    let peer = crate::daemon::peer_credentials(stream).ok();
    move || {
        peer.and_then(|peer| crate::update::selected_listener_startup(socket, Some(peer)))
            .map_or(Duration::ZERO, |(_, allowance)| allowance)
    }
}

fn startup_hello_with_allowance(
    stream: UnixStream,
    started: Instant,
    deadline_floor: Instant,
    inventory: Option<StartupInventory>,
    allowance: impl FnOnce() -> Duration,
) -> Result<crate::control::ControlClient, crate::control::ControlError> {
    crate::control::ControlClient::from_stream_with_startup_deadline(stream, || {
        deadline_floor.max(startup_restore_deadline(started, inventory) + allowance())
    })
}

fn validate_editor_daemon_installation(executable: &Path) -> Result<(), HostedTerminalStartError> {
    let editor_result = (|| {
        crate::instance::validate_editor_daemon_version(executable)?;
        if crate::install_guard::staged_owner_bin(
            executable,
            false,
            #[cfg(target_os = "macos")]
            None,
        )?
        .is_some()
        {
            return Err(io::Error::other(
                "Finish the staged Cagents update to connect Ceditor review alerts.",
            ));
        }
        Ok(())
    })();
    editor_result.map_err(HostedTerminalStartError::EditorInstallation)
}

/// The daemon binds its listener before restoring retained sessions and
/// accepts clients only once restoration finishes, so a connected socket
/// proves the reservation, not service. The handshake therefore shares the
/// startup allowance: an ordinary five-second reply budget turned a restore of
/// 34 sessions that took 5.5 s into a failed `daemon start` (#2400).
fn start_and_verify_daemon_at(
    socket: &Path,
    timeout: Duration,
    daemon_binary: &Path,
    scoped: bool,
    launch: impl FnMut(bool) -> io::Result<Child>,
) -> Result<crate::control::ControlClient, HostedTerminalStartError> {
    let started = Instant::now();
    let deadline = started + timeout;
    let connection = start_daemon_at(
        socket,
        timeout,
        daemon_binary,
        scoped,
        reserve_daemon_reaper,
        launch,
    );
    #[cfg(target_os = "macos")]
    if matches!(
        &connection,
        Err(HostedTerminalStartError::HostReadyTimeout { .. })
    ) {
        refuse_update_launch(socket)?;
        if let Some((owner, allowance)) = crate::update::selected_listener_startup(socket, None) {
            let deadline = deadline.max(started + STARTUP_BASE + allowance);
            return join_selected_daemon(socket, &owner, started, deadline);
        }
    }
    let stream = connection?;
    #[cfg(target_os = "macos")]
    let allowance = startup_allowance_for_stream(socket, &stream);
    verify_startup_stream(socket, stream, |stream| {
        #[cfg(target_os = "macos")]
        {
            // The winner may be the selected recovery daemon while our own
            // companion (for example Ceditor's) has no selected inventory.
            startup_hello_with_allowance(
                stream,
                started,
                deadline,
                StartupInventory::capture().ok(),
                allowance,
            )
        }
        #[cfg(not(target_os = "macos"))]
        crate::control::ControlClient::from_stream_until(stream, deadline)
    })
}

#[cfg(any(
    target_os = "macos",
    all(test, not(any(feature = "host", feature = "ui")))
))]
fn join_selected_daemon(
    socket: &Path,
    owner: &crate::pinned_process::PinnedProcess,
    started: Instant,
    deadline: Instant,
) -> Result<crate::control::ControlClient, HostedTerminalStartError> {
    let stream = connect_until_with_owner(socket, deadline, owner).map_err(|source| {
        if source.kind() == io::ErrorKind::TimedOut {
            HostedTerminalStartError::HostReadyTimeout {
                path: socket.to_owned(),
                timeout: deadline.duration_since(started),
            }
        } else {
            HostedTerminalStartError::HostSocket {
                path: socket.to_owned(),
                source,
            }
        }
    })?;
    // The selected daemon can consume its recovery evidence before accepting
    // the connection. Carry the admitted deadline into hello.
    verify_startup_stream(socket, stream, |stream| {
        crate::control::ControlClient::from_stream_with_startup_budget(stream, deadline)
    })
}

fn launch_is_updating(socket: &Path) -> Result<bool, HostedTerminalStartError> {
    crate::instance::daemon_launch_is_updating(socket)
        .map_err(|error| HostedTerminalStartError::HostStartup(error.to_string()))
}

fn refuse_update_launch(socket: &Path) -> Result<(), HostedTerminalStartError> {
    if launch_is_updating(socket)? {
        return Err(HostedTerminalStartError::UpdateInProgress(
            crate::instance::UpdateInProgress,
        ));
    }
    Ok(())
}

fn verify_startup_stream(
    socket: &Path,
    stream: UnixStream,
    connect: impl FnOnce(
        UnixStream,
    ) -> Result<crate::control::ControlClient, crate::control::ControlError>,
) -> Result<crate::control::ControlClient, HostedTerminalStartError> {
    // A serving daemon remains usable during review. An ordinary reader of
    // an update's bound-but-unready listener gets the normal handshake budget;
    // only an admitted/inherited launch may need checkpoint restoration time.
    let client = if launch_is_updating(socket)? {
        // An update's listener that doesn't answer yet is still restoring
        // the daemon the update is installing, as one that isn't listening
        // yet would be, so the caller hears that cagents is updating.
        return crate::control::ControlClient::from_stream(stream)
            .map_err(daemon_protocol_error)
            .map_err(updating_listener_error);
    } else {
        #[cfg(feature = "ui")]
        let health_request = crate::daemon_health::begin();
        let client = connect(stream);
        // A serving daemon that took the connection and never answered is
        // as unresponsive as one that ignores a request, so the window says
        // so and offers its restart. An update's listener is left out: it
        // may still be restoring, and is not yet the daemon to restart.
        #[cfg(feature = "ui")]
        crate::daemon_health::connection(socket, &client, health_request);
        client
    };
    client.map_err(daemon_protocol_error)
}

/// An update's listener that took the connection and did not answer it is
/// the update still in progress, not a hung daemon to restart.
fn updating_listener_error(error: HostedTerminalStartError) -> HostedTerminalStartError {
    match error {
        HostedTerminalStartError::HostProtocol(crate::control::ControlError::ReplyTimeout {
            ..
        }) => HostedTerminalStartError::UpdateInProgress(crate::instance::UpdateInProgress),
        error => error,
    }
}

fn existing_daemon_error(error: ControlError, remote: bool) -> HostedTerminalStartError {
    // A device's bridge can close or stop answering before any daemon reply.
    if remote
        && (matches!(error, ControlError::Connect(_))
            || error.is_connection_closed()
            || is_timeout_error(&error))
    {
        HostedTerminalStartError::Connect(error)
    } else {
        daemon_protocol_error(error)
    }
}

fn daemon_protocol_error(error: ControlError) -> HostedTerminalStartError {
    match error {
        ControlError::UnsupportedVersion { actual } => {
            HostedTerminalStartError::HostIncompatible { actual }
        }
        error => HostedTerminalStartError::HostProtocol(error),
    }
}

fn reserve_daemon_reaper() -> io::Result<mpsc::SyncSender<Child>> {
    let (sender, receiver) = mpsc::sync_channel::<Child>(1);
    thread::Builder::new()
        .name("cagentsd-reaper".into())
        .spawn(move || {
            if let Ok(mut child) = receiver.recv() {
                let _ = child.wait();
            }
        })?;
    Ok(sender)
}

struct DaemonStartupChild {
    child: Option<Child>,
    reaper: mpsc::SyncSender<Child>,
}

impl Drop for DaemonStartupChild {
    fn drop(&mut self) {
        if let Some(child) = self.child.take() {
            // The reserved waiter is in `recv` until this one handoff, so the
            // send can't fail. Nor is there a fallback to wait here: the child
            // is a running daemon, and the wait would last as long as it does.
            let _ = self.reaper.send(child);
        }
    }
}

fn start_daemon_at(
    socket: &Path,
    timeout: Duration,
    daemon_binary: &Path,
    mut scoped: bool,
    reserve_reaper: impl FnOnce() -> io::Result<mpsc::SyncSender<Child>>,
    mut launch: impl FnMut(bool) -> io::Result<Child>,
) -> Result<UnixStream, HostedTerminalStartError> {
    let launch_error = |source| HostedTerminalStartError::LaunchHost {
        path: daemon_binary.to_owned(),
        source,
    };
    // A daemon that has closed its listener still holds the lease until it
    // ends, and one started meanwhile exits at once. That exit says nothing
    // about the next, so it is launched again when the lease is free.
    let mut outlived_owner = another_daemon_holds_lease(socket)?;
    // Child does not reap on drop. Secure a waiter before either launch path.
    let reaper = reserve_reaper().map_err(HostedTerminalStartError::ReaperThread)?;
    let child = match launch(scoped) {
        Ok(child) => child,
        Err(source) if scoped => {
            tracing::warn!(target: "cagents::terminal::hosted",%source, "could not launch daemon user scope; using process-group fallback");
            scoped = false;
            launch(false).map_err(launch_error)?
        }
        Err(source) => return Err(launch_error(source)),
    };
    // Hand off the last successfully launched child on every exit, including unwinding.
    let mut startup_child = DaemonStartupChild {
        child: Some(child),
        reaper,
    };
    let started = Instant::now();
    loop {
        let status = startup_child
            .child
            .as_mut()
            .expect("startup owns its child until reaper handoff")
            .try_wait()
            .map_err(|error| HostedTerminalStartError::HostStartup(error.to_string()))?;
        match daemon_startup_ready(socket, timeout, started.elapsed(), status) {
            Ok(Some(stream)) => return Ok(stream),
            Ok(None) => thread::sleep(
                DAEMON_READY_POLL_INTERVAL.min(timeout.saturating_sub(started.elapsed())),
            ),
            Err(HostedTerminalStartError::HostExited { status, .. })
                if outlived_owner && started.elapsed() < timeout =>
            {
                tracing::info!(target: "cagents::terminal::hosted",%status, "the previous daemon has ended; launching the next one again");
                outlived_owner = false;
                // try_wait already reaped the first launch.
                startup_child.child = Some(launch(scoped).map_err(launch_error)?);
            }
            // A user manager may disappear or reject transient units after
            // our availability check. Fall back only after the launcher has
            // exited and no concurrent daemon owns the lease. Never terminate
            // an existing daemon or retry while restoration owns its lease,
            // nor when the exit code says the launcher had become the daemon.
            Err(HostedTerminalStartError::HostExited { status, .. })
                if scoped
                    && status.code() != Some(i32::from(crate::daemon::NEWER_STORE_EXIT))
                    && started.elapsed() < timeout =>
            {
                tracing::warn!(target: "cagents::terminal::hosted",%status, "daemon user scope exited before readiness; using process-group fallback");
                scoped = false;
                // try_wait already reaped the scope launcher.
                startup_child.child = Some(launch(false).map_err(launch_error)?);
            }
            Err(error) => return Err(error),
        }
    }
}

fn systemd_user_manager_available() -> bool {
    // The private manager socket exists independently of a graphical session's
    // D-Bus environment. No shell or global systemd environment is involved.
    cfg!(target_os = "linux")
        && std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .is_some_and(|runtime| runtime.join("systemd/private").exists())
}

/// Whether the user manager lets a scope outlive a process of it that the
/// kernel ended for want of memory. Scopes accept `OOMPolicy` from systemd 253.
/// Older ones refuse a launch that names it, and don't stop the scope.
fn scopes_take_oom_policy() -> bool {
    Command::new("systemd-run")
        .arg("--version")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .is_ok_and(|output| {
            systemd_version(&String::from_utf8_lossy(&output.stdout))
                .is_some_and(|version| version >= 253)
        })
}

/// The version in what a systemd tool says of itself, such as
/// `systemd 252 (252.39-1~deb12u1)`.
fn systemd_version(said: &str) -> Option<u32> {
    let version = said.strip_prefix("systemd ")?;
    let end = version
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(version.len());
    version[..end].parse().ok()
}

fn daemon_launch_command(
    daemon_binary: &Path,
    application: crate::notifications::Application,
    scoped: bool,
) -> Command {
    daemon_command(daemon_binary, application, scoped, &[])
}

/// The daemon's command, with `extra` arguments after its own, as a test
/// gives a stand-in daemon.
fn daemon_command(
    daemon_binary: &Path,
    application: crate::notifications::Application,
    scoped: bool,
    extra: &[&std::ffi::OsStr],
) -> Command {
    let mut arguments = Vec::with_capacity(extra.len() + 1);
    if application == crate::notifications::Application::Ceditor {
        arguments.push(std::ffi::OsStr::new(
            crate::instance::CEDITOR_NOTIFICATION_ARGUMENT,
        ));
    }
    arguments.extend_from_slice(extra);
    let mut command = if scoped {
        let mut command = Command::new("systemd-run");
        command.args(["--user", "--scope", "--quiet", "--collect"]);
        // By default systemd stops the whole scope, this daemon and every
        // chat and terminal it hosts, once the kernel ends one process in it
        // for want of memory, such as a command an automation checks first.
        if scopes_take_oom_policy() {
            command.arg("--property=OOMPolicy=continue");
        }
        // systemd may expand `$` in the command; only an argument with one
        // can change. systemd before 254 refuses the option that turns that
        // off, and the daemon would then start without a scope, so it is
        // passed only when an argument needs it.
        if std::iter::once(daemon_binary.as_os_str())
            .chain(arguments.iter().copied())
            .any(|argument| argument.as_encoded_bytes().contains(&b'$'))
        {
            command.arg("--expand-environment=no");
        }
        // Scope names are per launch rather than per installation: detached
        // provider/terminal holders can outlive their daemon during upgrades.
        command.arg(format!("--unit=cagentsd-{}", uuid::Uuid::new_v4()));
        command.arg("--").arg(daemon_binary);
        command
    } else {
        Command::new(daemon_binary)
    };
    crate::install_guard::sanitize_child_environment(&mut command);
    command.args(arguments);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        // A scope executes locally, preserving this exact sanitized environment
        // instead of inheriting stale variables from the user service manager.
        .env_remove(crate::instance::UI_LAUNCH_HANDSHAKE_ENV)
        .env_remove(crate::instance::UI_LAUNCH_RECOVERY_PROGRESS_ENV)
        .env_remove(crate::instance::UI_LAUNCH_FROM_APP_ENV)
        .env_remove(crate::instance::DEVELOPMENT_UI_LOG_ENV);
    command
}

fn spawn_daemon(
    daemon_binary: &Path,
    application: crate::notifications::Application,
    scoped: bool,
    replaced_current: Option<&str>,
) -> io::Result<Child> {
    let mut command = daemon_launch_command(daemon_binary, application, scoped);
    if let Some(broken) = replaced_current {
        command.env(crate::install::REPLACED_CURRENT_ENV, broken);
    } else {
        command.env_remove(crate::install::REPLACED_CURRENT_ENV);
    }
    // SAFETY: the hook performs only the close_range syscall before exec.
    unsafe {
        command.pre_exec(crate::daemon::seal_inherited_descriptors);
    }
    crate::descriptor_limit::inherit(&mut command);
    crate::instance::inherit_daemon_fence(&mut command)?;
    crate::daemon::lease_handoff::inherit_target_daemon_lease(&mut command)?;
    command.spawn()
}

/// Whether a daemon this process didn't hand its own lease to holds it.
fn another_daemon_holds_lease(socket: &Path) -> Result<bool, HostedTerminalStartError> {
    Ok(!crate::daemon::lease_handoff::has_inherited_lease()
        .map_err(|error| HostedTerminalStartError::HostStartup(error.to_string()))?
        && crate::daemon::HostLease::is_held_at(socket)
            .map_err(|error| HostedTerminalStartError::HostStartup(error.to_string()))?)
}

fn daemon_startup_ready(
    socket: &Path,
    timeout: Duration,
    elapsed: Duration,
    child_status: Option<ExitStatus>,
) -> Result<Option<UnixStream>, HostedTerminalStartError> {
    let started = Instant::now();
    let remaining = timeout.saturating_sub(elapsed);
    match connect_until(
        socket,
        started + remaining.min(DAEMON_READY_TIMEOUT),
        || false,
    ) {
        Ok(stream) => return Ok(Some(stream)),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound
                    | io::ErrorKind::ConnectionRefused
                    | io::ErrorKind::TimedOut
            ) => {}
        Err(source) => {
            return Err(HostedTerminalStartError::HostSocket {
                path: socket.to_owned(),
                source,
            });
        }
    }
    refuse_update_launch(socket)?;
    if let Some(status) = child_status {
        // A concurrent launch can win the lease while our child exits. Its
        // listener may not be bound yet; the lease proves its ownership.
        if !another_daemon_holds_lease(socket)? {
            return Err(HostedTerminalStartError::HostExited {
                path: socket.to_owned(),
                status,
            });
        }
    }
    if started.elapsed() >= remaining {
        return Err(HostedTerminalStartError::HostReadyTimeout {
            path: socket.to_owned(),
            timeout,
        });
    }
    Ok(None)
}

#[cfg(test)]
mod tests;
