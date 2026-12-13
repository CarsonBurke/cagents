//! Window-wide backend selection. The SSH carrier uses the user's existing
//! SSH trust configuration.
use crate::descriptor::OutputHangup;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs, io,
    os::fd::{AsFd, AsRawFd, BorrowedFd},
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex, OnceLock, TryLockError},
    thread,
    time::{Duration, Instant},
};

mod carrier;
use carrier::{Carrier, Greeting, Link, LinkEnd, LinkLifecycle, StartFailure};
mod identity;
mod key;
#[cfg(feature = "host")]
#[doc(hidden)]
pub use identity::load_or_create as load_or_create_id;
pub(crate) use identity::local_handshake;
pub use identity::{DeviceId, IdentityError, offer_local_identity, resolve_local_device_id};
pub use key::{DeviceKey, DeviceUnavailable};
mod multiplex;
#[cfg(test)]
mod no_start_tests;
pub mod placement;
pub mod provision;
mod reachability;
mod shared_ssh;
pub use shared_ssh::lead_shared_ssh_masters;
mod ssh_carrier;
use ssh_carrier::SshCarrier;
mod ssh_diagnostics;
pub use reachability::{
    ConnectionDiagnostics, ConnectionPath, Reachability, Recovery, StartupFailure, Unreachable,
    UnreachableReason, Unresponsive, reachability_kind, startup_failure, unreachable, unresponsive,
};
#[cfg(test)]
use ssh_diagnostics::ssh_reason;
use ssh_diagnostics::{network_failure, ssh_exit_diagnostics};
#[cfg(all(feature = "test-support", feature = "ui", target_os = "linux"))]
#[doc(hidden)]
pub mod test_support;
pub mod window_retirement;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Device {
    pub name: String,
    /// An SSH config Host alias, optionally user@host. Options are forbidden.
    pub host: String,
    /// Absolute path, `~/` path in the device user's home, or shell command
    /// name of the remote CLI.
    #[serde(default = "default_executable")]
    pub executable: String,
}
const DEFAULT_EXECUTABLE: &str = "cagents";

fn default_executable() -> String {
    DEFAULT_EXECUTABLE.into()
}
#[derive(Default, Serialize, Deserialize)]
struct Devices {
    #[serde(default)]
    devices: Vec<SavedDevice>,
}

#[derive(Serialize, Deserialize)]
#[serde(from = "SavedDeviceFields")]
struct SavedDevice {
    #[serde(flatten)]
    device: Device,
    // The legacy fields still route the connection over SSH. Preserve any
    // explicit carrier on disk without assigning one to new profiles.
    #[serde(skip_serializing_if = "Option::is_none")]
    carrier: Option<Box<serde_json::value::RawValue>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    device_id: Option<DeviceId>,
}

// Accept the same field order for legacy positional entries as well as
// allowing extra keys in object entries.
#[derive(Deserialize)]
#[serde(rename = "Device")]
struct SavedDeviceFields {
    name: String,
    host: String,
    #[serde(default = "default_executable")]
    executable: String,
    #[serde(default)]
    carrier: Option<Box<serde_json::value::RawValue>>,
    #[serde(default)]
    device_id: Option<DeviceId>,
}

impl From<SavedDeviceFields> for SavedDevice {
    fn from(fields: SavedDeviceFields) -> Self {
        Self {
            device: Device {
                name: fields.name,
                host: fields.host,
                executable: fields.executable,
            },
            carrier: fields.carrier,
            device_id: fields.device_id,
        }
    }
}

/// A selection captures a validated profile rather than consulting mutable
/// configuration while sessions are live. Each registry entry owns one context
/// for the life of the process.
struct ConnectionContext {
    device: Device,
    binding: Option<identity::Binding>,
    carrier: Arc<dyn Carrier>,
    no_start: bool,
    environment: OnceLock<
        std::collections::BTreeMap<
            crate::agent::Provider,
            std::collections::BTreeMap<String, String>,
        >,
    >,
    home: OnceLock<PathBuf>,
    shell: OnceLock<String>,
    // Existing-only readers and explicit starts keep separate transports.
    bridges: Mutex<[Option<Bridge>; 2]>,
    /// Every bridge directory this context has created, including retired
    /// ones whose socket may still hold a buffered reply. A handshake on one
    /// of them uses this context's identity. A bridge is replaced only after
    /// its worker stops, so this grows by one entry per lost transport.
    directories: Mutex<Vec<PathBuf>>,
    closed: std::sync::atomic::AtomicBool,
}
impl ConnectionContext {
    #[cfg(any(
        test,
        all(feature = "test-support", feature = "ui", target_os = "linux")
    ))]
    fn new(device: Device) -> Self {
        Self::with_binding(device, None)
    }

    fn with_binding(device: Device, binding: Option<identity::Binding>) -> Self {
        Self {
            device,
            binding,
            carrier: Arc::new(SshCarrier),
            // Retain inherited policy before deferred bridge work. Window
            // restoration is transient and remains an operation-level policy.
            no_start: crate::control::daemon_autostart_disabled(),
            environment: OnceLock::new(),
            home: OnceLock::new(),
            shell: OnceLock::new(),
            bridges: Mutex::new([None, None]),
            directories: Mutex::new(Vec::new()),
            closed: std::sync::atomic::AtomicBool::new(false),
        }
    }
    fn close(&self) {
        // Serialize closure with bridge initialization. Existing consumers may
        // retain their streams, but no caller can reopen a closed context.
        let mut bridges = self.bridges.lock().unwrap_or_else(|p| p.into_inner());
        self.closed
            .store(true, std::sync::atomic::Ordering::Release);
        for bridge in bridges.iter_mut() {
            drop(bridge.take());
        }
    }

    fn owns_directory(&self, directory: &Path) -> bool {
        // Newest first: requests mostly reach the bridge in use.
        self.directories
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .rev()
            .any(|owned| owned == directory)
    }
}
impl Drop for ConnectionContext {
    fn drop(&mut self) {
        self.close();
    }
}
/// The endpoints available to this process. The local daemon is the primary
/// unless startup selected a saved profile. Further saved devices can join
/// for the rest of the process; their contexts are never freed, so an
/// endpoint stays valid in any worker that captured it.
pub struct DeviceRegistry {
    remotes: std::sync::RwLock<BTreeMap<String, &'static ConnectionContext>>,
    primary: OnceLock<&'static ConnectionContext>,
}

impl DeviceRegistry {
    const fn new() -> Self {
        Self {
            remotes: std::sync::RwLock::new(BTreeMap::new()),
            primary: OnceLock::new(),
        }
    }

    fn remotes(
        &self,
    ) -> std::sync::RwLockReadGuard<'_, BTreeMap<String, &'static ConnectionContext>> {
        self.remotes.read().unwrap_or_else(|p| p.into_inner())
    }

    /// Make `context` the primary. A process selects its primary once.
    fn select_primary(&self, context: ConnectionContext) -> io::Result<()> {
        let mut remotes = self.remotes.write().unwrap_or_else(|p| p.into_inner());
        if self.primary.get().is_some() || remotes.contains_key(&context.device.name) {
            return Err(io::Error::other("device is already selected"));
        }
        let context: &'static ConnectionContext = Box::leak(Box::new(context));
        remotes.insert(context.device.name.clone(), context);
        self.primary
            .set(context)
            .map_err(|_| io::Error::other("device is already selected"))
    }

    /// Add `context` beside the primary, or return the entry already
    /// registered under its name.
    fn insert(&self, context: ConnectionContext) -> DeviceEndpoint {
        let mut remotes = self.remotes.write().unwrap_or_else(|p| p.into_inner());
        let entry = remotes
            .entry(context.device.name.clone())
            .or_insert_with(|| Box::leak(Box::new(context)));
        DeviceEndpoint(Some(*entry))
    }

    pub fn primary(&self) -> DeviceEndpoint {
        DeviceEndpoint(self.primary.get().copied())
    }

    /// The endpoint of the saved device `name`, connecting it to this process
    /// if it is not already. Its first handshake binds or verifies the
    /// profile's device ID, as the primary's does. Starting no bridge, this
    /// reads only the profile.
    pub fn connect_saved(&self, name: &str) -> io::Result<DeviceEndpoint> {
        self.connect_saved_from(configuration_path()?, name)
    }

    fn connect_saved_from(&self, configuration: PathBuf, name: &str) -> io::Result<DeviceEndpoint> {
        validate_name(name)?;
        if let Some(context) = self.remotes().get(name) {
            return Ok(DeviceEndpoint(Some(*context)));
        }
        let saved = read_devices(&configuration)?
            .into_iter()
            .find(|saved| saved.device.name == name)
            .ok_or_else(|| io::Error::other(format!("unknown device {name:?}")))?;
        let binding = identity::Binding::new(configuration, saved.device_id);
        let endpoint = self.insert(ConnectionContext::with_binding(saved.device, Some(binding)));
        crate::descriptor_limit::raise();
        Ok(endpoint)
    }

    /// The remote endpoint registered under `name`, if any.
    pub fn remote_by_name(&self, name: &str) -> Option<DeviceEndpoint> {
        self.remotes()
            .get(name)
            .map(|context| DeviceEndpoint(Some(*context)))
    }

    /// A remote daemon becomes addressable by ID once its profile is bound.
    pub fn remote_by_id(&self, id: DeviceId) -> Option<DeviceEndpoint> {
        self.remotes()
            .values()
            .find(|context| {
                context
                    .binding
                    .as_ref()
                    .and_then(identity::Binding::expected)
                    == Some(id)
            })
            .map(|context| DeviceEndpoint(Some(*context)))
    }

    /// The entry whose bridge created `directory`.
    fn owner_of(&self, directory: &Path) -> Option<&'static ConnectionContext> {
        self.remotes()
            .values()
            .copied()
            .find(|context| context.owns_directory(directory))
    }

    /// The endpoint whose daemon `socket` reaches: a connected device's
    /// bridge, or this computer's daemon. Another device's bridge is known
    /// by the directory its entry created, never guessed from a path.
    pub fn endpoint_of_socket(&self, socket: &Path) -> Option<DeviceEndpoint> {
        self.endpoint_of_socket_beside(socket, || {
            crate::terminal::ipc::local_daemon_socket_path().ok()
        })
    }

    /// [`Self::endpoint_of_socket`], with this computer's daemon socket
    /// given by `local`, asked only for a socket that is no bridge.
    #[doc(hidden)]
    pub fn endpoint_of_socket_beside(
        &self,
        socket: &Path,
        local: impl FnOnce() -> Option<PathBuf>,
    ) -> Option<DeviceEndpoint> {
        if let Some(directory) = bridge_directory(socket) {
            return self
                .owner_of(directory)
                .map(|context| DeviceEndpoint(Some(context)));
        }
        local()
            .is_some_and(|local| local == socket)
            .then_some(DeviceEndpoint::LOCAL)
    }

    fn close_all(&self) {
        // Closing waits for each bridge's transport, so it happens outside
        // the registry lock.
        let contexts: Vec<_> = self.remotes().values().copied().collect();
        for context in contexts {
            context.close();
        }
    }
}

/// An explicit local or remote daemon endpoint. Remote endpoints retain the
/// connection context of their registry entry. Two endpoints are equal when
/// they name the same entry.
#[derive(Clone, Copy)]
pub struct DeviceEndpoint(Option<&'static ConnectionContext>);

impl DeviceEndpoint {
    /// This computer's daemon.
    pub const LOCAL: Self = Self(None);

    pub fn profile(self) -> Option<&'static Device> {
        self.0.map(|context| &context.device)
    }

    pub fn is_remote(self) -> bool {
        self.0.is_some()
    }

    /// The daemon's ID. A remote profile binds it on its first handshake
    /// with a daemon that reports one. This computer's is known only once
    /// the process calls [`offer_local_identity`], and is what its daemon
    /// reported to the latest local handshake.
    pub fn device_id(self) -> Option<DeviceId> {
        match self.0 {
            Some(context) => context
                .binding
                .as_ref()
                .and_then(identity::Binding::expected),
            None => identity::local_id(),
        }
    }

    /// Whether work nobody asked for may start this endpoint's daemon or
    /// device bridge, as [`unattended_start_allowed`] says of the primary's.
    pub fn unattended_start_allowed(self) -> bool {
        !self.0.map_or_else(process_no_start, context_no_start)
    }

    /// The endpoint's socket under the ordinary start policy, as
    /// [`crate::terminal::ipc::daemon_socket_path`] resolves the primary's.
    pub fn socket_path(self) -> io::Result<PathBuf> {
        match self.0 {
            Some(context) => context.socket_path_with_policy(context_no_start(context)),
            None => crate::terminal::ipc::local_daemon_socket_path(),
        }
    }

    /// The socket for an action a person asked for, which may start a remote
    /// daemon even while background readers may not.
    pub fn socket_path_for_explicit_action(self) -> io::Result<PathBuf> {
        match self.0 {
            Some(context) => {
                context.socket_path_with_policy(crate::control::daemon_autostart_disabled())
            }
            None => crate::terminal::ipc::local_daemon_socket_path(),
        }
    }

    /// Resolve the endpoint without starting its daemon.
    pub fn existing_socket_path(self) -> io::Result<PathBuf> {
        match self.0 {
            Some(context) => context.socket_path_with_policy(true),
            None => crate::terminal::ipc::local_daemon_socket_path(),
        }
    }
}

impl PartialEq for DeviceEndpoint {
    fn eq(&self, other: &Self) -> bool {
        self.0.map(std::ptr::from_ref) == other.0.map(std::ptr::from_ref)
    }
}
impl Eq for DeviceEndpoint {}

impl std::hash::Hash for DeviceEndpoint {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(&self.0.map(std::ptr::from_ref), state);
    }
}

impl std::fmt::Debug for DeviceEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.profile() {
            Some(device) => write!(f, "DeviceEndpoint({:?})", device.name),
            None => f.write_str("DeviceEndpoint(local)"),
        }
    }
}

static REGISTRY: DeviceRegistry = DeviceRegistry::new();

pub fn registry() -> &'static DeviceRegistry {
    &REGISTRY
}

fn primary_context() -> Option<&'static ConnectionContext> {
    registry().primary().0
}
/// Whether the primary daemon runs on another device.
pub fn is_remote() -> bool {
    registry().primary().is_remote()
}
/// `--device local` names this computer outright, so a window is not sent on
/// to the device it last showed.
static LOCAL_CHOSEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// sshd admits `MaxSessions` (10 by default) streams per connection; a refused
/// one reconnects in full, so each master carries fewer and the next takes over.
const STREAMS_PER_MASTER: usize = 8;
/// Bridges the gaps between one process's connections, and bounds how long an
/// authenticated transport outlives a process that died without `Cleanup`.
const MASTER_PERSIST_SECONDS: u32 = 60;
/// Exceeds `ConnectTimeout`. A stream still connected then without a master
/// either cannot multiplex here or is authenticating unusually slowly, so later
/// streams stop waiting on one for `MULTIPLEX_RETRY`.
const MASTER_START_TIMEOUT: Duration = Duration::from_secs(20);
const MULTIPLEX_RETRY: Duration = Duration::from_secs(300);
/// `ssh -O exit` answers a healthy master in milliseconds. One that does not
/// answer would hold process exit for `ConnectTimeout` and then log in afresh.
const MASTER_EXIT_TIMEOUT: Duration = Duration::from_secs(2);

pub const BRIDGE_ABSENT_EXIT: u8 = 69;
const BRIDGE_ABSENT_MARKER: &str = "cagents daemon bridge: daemon_not_running";
pub const BRIDGE_TRANSITION_EXIT: u8 = 75;
const BRIDGE_TRANSITION_MARKER: &str = "cagents daemon bridge: daemon_transitioning";
const BRIDGE_RESERVATION_MARKER: &str = "cagents daemon bridge: reservation_only";
/// The multiplexed SSH command ran, before it looked up or started cagents.
const BRIDGE_LOGIN_MARKER: &str = "cagents daemon bridge: logged_in";
/// What a device bridge writes to stderr as it starts, before it looks for
/// its daemon: SSH logged in and ran cagents there, so a device that then
/// says nothing is slow rather than unreachable. An older bridge never says
/// it, and its silence reads as before.
const BRIDGE_STARTED_MARKER: &str = "cagents daemon bridge: started";
#[derive(Debug)]
struct DaemonNotRunning;
impl std::fmt::Display for DaemonNotRunning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The selected device daemon is not running; omit --no-start to start it")
    }
}
impl std::error::Error for DaemonNotRunning {}
pub fn daemon_absent(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|error| error.is::<DaemonNotRunning>())
}
#[derive(Debug)]
struct DaemonTransitioning {
    reservation_only: bool,
}

impl std::fmt::Display for DaemonTransitioning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The inventory lease is held but the daemon is not accepting connections")
    }
}

impl std::error::Error for DaemonTransitioning {}

pub fn daemon_transitioning(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|error| error.is::<DaemonTransitioning>())
}
/// The selected device's daemon speaks another protocol than this computer's
/// executables, so no window or command here can use it. Which side is older
/// decides which installation needs updating.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Incompatible {
    pub device: String,
    /// The protocol the device's daemon speaks.
    pub actual: u16,
}
impl Incompatible {
    /// Whether the device runs an older build.
    pub fn device_is_older(&self) -> bool {
        self.actual < crate::terminal_ipc::PROTOCOL_VERSION
    }
}
/// Whether this version requires the older daemon to be stopped before updating.
pub fn requires_offline_update(protocol: u16) -> bool {
    protocol < crate::terminal_ipc::PROTOCOL_VERSION
        && !crate::update::source::is_qualified_source(protocol)
}

/// The next step for a device whose running daemon cannot transfer its sessions.
pub fn offline_update_instructions(device: &str) -> String {
    format!(
        "Save your work and quit every Cagents window on {device}. Then stop its cagents daemon and update cagents there before reconnecting."
    )
}

impl std::fmt::Display for Incompatible {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { device, actual } = self;
        let ours = crate::terminal_ipc::PROTOCOL_VERSION;
        if self.device_is_older() {
            write!(
                f,
                "{device} runs an older cagents (protocol {actual}) than this computer (protocol {ours}). "
            )?;
            if requires_offline_update(*actual) {
                f.write_str(&offline_update_instructions(device))
            } else {
                write!(
                    f,
                    "Run `cagents device update {device}` to review and install this computer's version there."
                )
            }
        } else {
            write!(
                f,
                "{device} runs a newer cagents (protocol {actual}) than this computer (protocol {ours}). Update cagents on this computer, then connect again."
            )
        }
    }
}
impl std::error::Error for Incompatible {}
/// The protocol mismatch `error` reports, if it is one.
pub fn incompatible(error: &io::Error) -> Option<&Incompatible> {
    error.get_ref().and_then(|error| error.downcast_ref())
}
/// Whether the selected device's no-start bridge found no daemon running.
pub fn existing_daemon_missing() -> bool {
    registry().primary().existing_daemon_missing()
}
/// What the selected device's newest stream reported when it failed.
pub fn newest_stream_diagnostic() -> Option<String> {
    let stream = selected_transport(bridge_no_start())?.newest_stream()?;
    stream.failure().diagnostic(stream.carrier())
}

/// Path information, when measured or reported by the selected carrier.
pub fn connection_diagnostics() -> Option<ConnectionDiagnostics> {
    selected_transport(bridge_no_start())?
        .newest_stream()?
        .carrier()
        .connection()
}

/// What a failed read-only bridge established about the device.
pub enum RemoteStatusRefusal {
    LeaseHeld { daemon_present: bool },
    OldCli,
}

pub fn remote_status_refusal() -> Option<RemoteStatusRefusal> {
    let failure = selected_transport(true)?.newest_stream()?.failure();
    if let Some(daemon_present) = failure.held_lease_daemon_present {
        Some(RemoteStatusRefusal::LeaseHeld { daemon_present })
    } else if failure.old_cli {
        Some(RemoteStatusRefusal::OldCli)
    } else {
        None
    }
}

// Best effort: `eprintln!` would panic, ending the bridge before it serves
// anything, if SSH has already closed stderr.
pub fn report_absent_bridge() {
    use io::Write as _;
    let _ = writeln!(io::stderr().lock(), "{BRIDGE_ABSENT_MARKER}");
}
pub fn report_transitioning_bridge(error: &io::Error) {
    use io::Write as _;
    let mut stderr = io::stderr().lock();
    let _ = writeln!(stderr, "{BRIDGE_TRANSITION_MARKER}");
    // Older clients and other bridge consumers still see the held lease.
    if error
        .get_ref()
        .and_then(|cause| cause.downcast_ref::<DaemonTransitioning>())
        .is_some_and(|transition| transition.reservation_only)
    {
        let _ = writeln!(stderr, "{BRIDGE_RESERVATION_MARKER}");
    }
}

pub fn report_bridge_started() {
    use io::Write as _;
    let _ = writeln!(io::stderr().lock(), "{BRIDGE_STARTED_MARKER}");
}
/// How long a command or window waits for a device's first answer.
fn answer_wait() -> String {
    let seconds = crate::control::REMOTE_HANDSHAKE_TIMEOUT.as_secs();
    format!("{seconds} seconds")
}
/// How far a stream got on the device before any daemon reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum Reached {
    /// The carrier established contact with the peer.
    PeerReached = 1,
    /// cagents started there and said so.
    BridgeStarted = 2,
}
/// One stream's progress, which only that stream writes. A device's
/// state is the newest stream's, so another stream starting or ending does
/// not answer for the one a caller waited on.
#[derive(Default)]
struct StreamStatus {
    /// The device has sent something back on this stream.
    answered: std::sync::atomic::AtomicBool,
    /// The stream is waiting for its first reply, or was when the caller left.
    /// Retained on caller departure so a timed-out handshake can classify it.
    awaiting: std::sync::atomic::AtomicBool,
    /// A [`Reached`] as `u8`, or 0 for nothing known.
    reached: std::sync::atomic::AtomicU8,
    /// The private master socket used by this stream, when multiplexing.
    control: Option<String>,
    /// The session this stream is carried on, whose progress is its own.
    session: Mutex<Option<Arc<StreamStatus>>>,
    planned_carrier: CarrierDiagnostics,
    dial_failure_carrier: OnceLock<CarrierDiagnostics>,
    failure: Mutex<StreamFailure>,
}
/// The diagnostic context supplied by a carrier when it opens a session or fails to dial.
#[derive(Clone, Copy, Debug, Default)]
pub enum CarrierDiagnostics {
    #[default]
    Ssh,
    Peer(Option<ConnectionDiagnostics>),
}

impl CarrierDiagnostics {
    fn peer_label(self, device: &Device) -> &str {
        match self {
            Self::Ssh => &device.host,
            Self::Peer(_) => &device.name,
        }
    }

    fn connection(self) -> Option<ConnectionDiagnostics> {
        match self {
            Self::Ssh => None,
            Self::Peer(connection) => connection,
        }
    }

    fn recovery(self, device: &Device) -> Recovery {
        match self {
            Self::Ssh => Recovery::ssh(device),
            Self::Peer(_) => Recovery::Retry,
        }
    }
}

#[derive(Clone, Default)]
struct StreamFailure {
    unreachable: Option<UnreachableReason>,
    /// The remote bridge explicitly reported that its daemon was absent.
    daemon_missing: bool,
    /// Daemon presence reported by a bridge that found a held lease.
    /// Older bridges reported only the lease, which counts as presence.
    held_lease_daemon_present: Option<bool>,
    old_cli: bool,
    /// The diagnostic for any other failure of this stream.
    diagnostic: Option<String>,
}
impl StreamFailure {
    fn diagnostic(self, carrier: CarrierDiagnostics) -> Option<String> {
        let detail = self
            .unreachable
            .map(|reason| reason.to_string())
            .or(self.diagnostic);
        match (detail, carrier.connection()) {
            (Some(detail), Some(connection)) => Some(format!("{detail} ({connection})")),
            (None, Some(connection)) => Some(connection.to_string()),
            (detail, None) => detail,
        }
    }
}

impl StreamStatus {
    fn new(control: Option<&str>, peer_reached: bool, planned_carrier: CarrierDiagnostics) -> Self {
        Self {
            awaiting: true.into(),
            reached: (if peer_reached {
                Reached::PeerReached as u8
            } else {
                0
            })
            .into(),
            control: control.map(str::to_owned),
            planned_carrier,
            ..Self::default()
        }
    }

    fn failure(&self) -> StreamFailure {
        self.failure
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn carrier(&self) -> CarrierDiagnostics {
        self.progress().1
    }

    fn observe_login(&self) {
        if self.reached().is_none() && self.control.as_deref().is_some_and(master_listening) {
            self.reach(Reached::PeerReached);
        }
    }

    fn reach(&self, reached: Reached) {
        self.reached
            .fetch_max(reached as u8, std::sync::atomic::Ordering::AcqRel);
    }
    fn reached(&self) -> Option<Reached> {
        self.progress().0
    }

    /// Reads both values from the same session, even if a retry moves the stream.
    fn progress(&self) -> (Option<Reached>, CarrierDiagnostics) {
        use std::sync::atomic::Ordering;

        let own = self.reached.load(Ordering::Acquire);
        let session = self.session.lock().unwrap_or_else(|p| p.into_inner());
        let (peer, carrier) = session
            .as_ref()
            .map_or((0, self.planned_carrier), |session| {
                (
                    session.reached.load(Ordering::Acquire),
                    session.planned_carrier,
                )
            });
        let carrier = self.dial_failure_carrier.get().copied().unwrap_or(carrier);
        let reached = match own.max(peer) {
            1 => Some(Reached::PeerReached),
            2 => Some(Reached::BridgeStarted),
            _ => None,
        };
        (reached, carrier)
    }

    fn assess(&self, failure: &StreamFailure) -> (Option<Silence>, CarrierDiagnostics) {
        if let Some(reason) = &failure.unreachable {
            return (Some(Silence::Unreachable(reason.clone())), self.carrier());
        }
        if !self.awaiting.load(std::sync::atomic::Ordering::Acquire) {
            return (None, self.carrier());
        }
        // The master can publish after the shorter coordination wait expires.
        self.observe_login();
        let (reached, carrier) = self.progress();
        let silence = match reached {
            Some(reached) => Silence::Slow(reached),
            None => Silence::Unreachable(UnreachableReason::TimedOut),
        };
        (Some(silence), carrier)
    }
}
/// Why the newest stream to a device gave nothing back.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Silence {
    /// The carrier could not reach the device.
    Unreachable(UnreachableReason),
    /// The carrier reached it, but nothing came back before the caller gave up.
    Slow(Reached),
}
fn selected_transport(no_start: bool) -> Option<Arc<Transport>> {
    primary_context().and_then(|context| context_transport(context, no_start))
}

fn context_transport(context: &ConnectionContext, no_start: bool) -> Option<Arc<Transport>> {
    context.bridges.lock().unwrap_or_else(|p| p.into_inner())[usize::from(no_start)]
        .as_ref()
        .map(|bridge| bridge.transport.clone())
}

impl DeviceEndpoint {
    /// Whether the newest stream to this device's existing daemon found no
    /// daemon running there. Never for this computer, which has no bridge.
    pub fn existing_daemon_missing(self) -> bool {
        self.0
            .and_then(|context| context_transport(context, true))
            .and_then(|transport| transport.newest_stream())
            .is_some_and(|stream| stream.failure().daemon_missing)
    }
}

#[cfg(test)]
fn silence(status: &StreamStatus, failure: &StreamFailure) -> Option<Silence> {
    status.assess(failure).0
}

pub fn selected() -> Option<&'static Device> {
    registry().primary().profile()
}
/// Identity policy for a daemon connection routed through one of this
/// process's device bridges.
#[doc(hidden)]
pub struct RemoteHandshake(Owner);

enum Owner {
    Entry {
        context: &'static ConnectionContext,
        binding: &'static identity::Binding,
    },
    /// A bridge-shaped socket no registry entry created. Refuse it rather
    /// than guess which device should answer there.
    Unowned,
}

impl RemoteHandshake {
    pub fn expected_id(&self) -> Option<DeviceId> {
        match &self.0 {
            Owner::Entry { binding, .. } => binding.expected(),
            Owner::Unowned => None,
        }
    }

    /// Refuse a bridge no registry entry owns before anything is written to
    /// it, so the hello's proof and resume cursors never reach it.
    pub fn admit(&self) -> Result<(), IdentityError> {
        match &self.0 {
            Owner::Entry { .. } => Ok(()),
            Owner::Unowned => Err(IdentityError::Unowned),
        }
    }

    pub fn verify(&self, reported: Option<DeviceId>) -> Result<(), IdentityError> {
        match &self.0 {
            Owner::Entry { context, binding } => binding.check(&context.device, reported),
            Owner::Unowned => Err(IdentityError::Unowned),
        }
    }
}

/// The identity policy of the registry entry whose bridge `stream` connects
/// through, including a retired bridge whose socket may still have a reply
/// buffered. Explicit local sockets have a different path.
#[doc(hidden)]
pub fn remote_handshake(stream: &UnixStream) -> Option<RemoteHandshake> {
    let address = stream.peer_addr().ok()?;
    let directory = bridge_directory(address.as_pathname()?)?;
    let Some(context) = registry().owner_of(directory) else {
        return Some(RemoteHandshake(Owner::Unowned));
    };
    let binding = context.binding.as_ref()?;
    Some(RemoteHandshake(Owner::Entry { context, binding }))
}

/// Whether `stream` connects through a device bridge, whichever device owns
/// it, rather than to a daemon on this computer.
#[doc(hidden)]
pub fn is_bridge_stream(stream: &UnixStream) -> bool {
    stream
        .peer_addr()
        .ok()
        .and_then(|address| address.as_pathname().map(is_bridge_socket))
        .unwrap_or(false)
}

/// Whether `socket` is shaped like a device bridge's socket.
#[doc(hidden)]
pub fn is_bridge_socket(socket: &Path) -> bool {
    bridge_directory(socket).is_some()
}

/// The bridge directory of a socket path shaped like a device bridge's.
fn bridge_directory(path: &Path) -> Option<&Path> {
    let directory = path.parent()?;
    let token = directory.file_name()?.to_str()?.strip_prefix("device-")?;
    (path.file_name()?.to_str()? == "daemon.sock"
        && token.len() == 12
        && token.bytes().all(|byte| byte.is_ascii_hexdigit()))
    .then_some(directory)
}

/// Whether this process was asked for this computer by name.
pub fn local_chosen() -> bool {
    LOCAL_CHOSEN.load(std::sync::atomic::Ordering::Relaxed)
}
pub fn configuration_path() -> io::Result<PathBuf> {
    crate::instance::project_dirs()
        .map(|dirs| dirs.config_dir().join("devices.json"))
        .ok_or_else(|| io::Error::other("configuration directory unavailable"))
}
pub fn list() -> io::Result<Vec<Device>> {
    list_from_path(&configuration_path()?)
}

/// The names saved devices had when this process last read or wrote
/// `devices.json`, by ID. A device that has since been removed keeps the
/// name it was last saved under, which still names it best.
static SAVED_NAMES: std::sync::RwLock<BTreeMap<DeviceId, String>> =
    std::sync::RwLock::new(BTreeMap::new());

fn remember_names(devices: &[SavedDevice]) {
    let mut names = SAVED_NAMES.write().unwrap_or_else(|p| p.into_inner());
    for saved in devices {
        if let Some(id) = saved.device_id {
            names.insert(id, saved.device.name.clone());
        }
    }
}

/// The name of the saved device `id`, whether or not it is connected: what
/// a message about a device that isn't answering calls it. It reads no
/// file, so a view may ask: it answers from the last time this process read
/// or wrote the saved devices, as starting up and opening the device menu do.
pub fn saved_name(id: DeviceId) -> Option<String> {
    SAVED_NAMES
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .get(&id)
        .cloned()
}

/// The reader refuses a larger registry, so the writer must never produce one.
const MAX_DEVICES: usize = 64;
const MAX_CONFIGURATION_BYTES: usize = 64 * 1024;

fn list_from_path(path: &Path) -> io::Result<Vec<Device>> {
    Ok(read_devices(path)?
        .into_iter()
        .map(|saved| saved.device)
        .collect())
}

fn read_devices(path: &Path) -> io::Result<Vec<SavedDevice>> {
    use std::{io::Read, os::unix::fs::OpenOptionsExt};
    // A configuration source must be a regular file. Open nonblocking before
    // checking the descriptor so a FIFO cannot wait for a writer; ordinary
    // symlinks to regular configurations retain their existing behavior.
    let bytes = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .and_then(|file| {
            if !file.metadata()?.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "devices.json must be a regular file",
                ));
            }
            let mut bytes = Vec::new();
            file.take(MAX_CONFIGURATION_BYTES as u64 + 1)
                .read_to_end(&mut bytes)?;
            Ok(bytes)
        });
    match bytes {
        Ok(bytes) => {
            if bytes.len() > MAX_CONFIGURATION_BYTES {
                return Err(io::Error::other("devices.json exceeds 64 KiB"));
            }
            let config: Devices = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
            if config.devices.len() > MAX_DEVICES {
                return Err(io::Error::other("configure at most 64 devices"));
            }
            for saved in &config.devices {
                validate(&saved.device)?;
            }
            let mut names = std::collections::HashSet::new();
            if config
                .devices
                .iter()
                .any(|saved| !names.insert(&saved.device.name))
            {
                return Err(io::Error::other("duplicate device name"));
            }
            remember_names(&config.devices);
            Ok(config.devices)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}
/// Whether `name` can name a saved device.
pub fn validate_name(name: &str) -> io::Result<()> {
    if name == "local"
        || name.is_empty()
        || name.len() > 16
        || !name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    {
        return Err(io::Error::other(
            "device names must be 1–16 ASCII letters, digits, hyphens or underscores; local is reserved",
        ));
    }
    Ok(())
}
fn validate(device: &Device) -> io::Result<()> {
    validate_name(&device.name)?;
    if device.host.is_empty()
        || device.host.starts_with('-')
        || device
            .host
            .bytes()
            .any(|c| c.is_ascii_whitespace() || c.is_ascii_control())
        || device.executable.is_empty()
        || device.executable.bytes().any(|c| c.is_ascii_control())
    {
        return Err(io::Error::other("invalid SSH host or remote executable"));
    }
    Ok(())
}
pub fn select(name: Option<&str>) -> io::Result<()> {
    if name == Some("local") {
        LOCAL_CHOSEN.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    let Some(name) = name.filter(|name| *name != "local") else {
        return Ok(());
    };
    let configuration = configuration_path()?;
    let saved = read_devices(&configuration)?
        .into_iter()
        .find(|saved| saved.device.name == name)
        .ok_or_else(|| {
            io::Error::other(format!(
                "unknown device {name:?}; configure {}",
                configuration.display()
            ))
        })?;
    // Before the selection itself, so nothing that sees it still finds this
    // process acting for the local computer.
    crate::device_selection::select_remote();
    let binding = identity::Binding::new(configuration, saved.device_id);
    REGISTRY.select_primary(ConnectionContext::with_binding(saved.device, Some(binding)))?;
    // Every daemon connection is now an SSH stream costing about ten
    // descriptors. At the customary soft limit, a window holding its cards
    // and chats ran out at about ninety, and the bridge then dropped each new
    // connection with its request unread, which its client read as a reset.
    // SSH, which polls, keeps the raised limit: restoring it takes a
    // pre-exec hook, which would make each stream's spawn of this large
    // process a full fork rather than a `posix_spawn`. cagents' own
    // executables, which start rarely, get back the limit this process was
    // given (`descriptor_limit::companion`), so a daemon one of them starts
    // still gives its terminals that limit.
    crate::descriptor_limit::raise();
    Ok(())
}
/// A namespace independent of both the local primary window and other devices.
pub fn window_slot(slot: Option<&str>) -> io::Result<Option<String>> {
    if let Some(slot) = slot {
        crate::instance::validate_window_slot(slot)?;
    }
    match selected() {
        None => {
            if slot.is_some_and(|slot| slot.starts_with("device-")) {
                return Err(io::Error::other(
                    "window names beginning device- are reserved for device windows",
                ));
            }
            Ok(slot.map(str::to_owned))
        }
        Some(device) => Ok(Some(scoped_window_slot(
            &device.name,
            slot.unwrap_or(crate::instance::PRIMARY_WINDOW),
        ))),
    }
}
pub fn scoped_window_slot(device: &str, slot: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(format!("{device}\0{slot}"));
    let mut suffix = String::new();
    for byte in &digest[..8] {
        use std::fmt::Write;
        let _ = write!(suffix, "{byte:02x}");
    }
    format!("device-{suffix}")
}
// Keep the same width as a named device slot so older launchers can reopen
// the exact name within the same Unix-socket path budget. Named hashes are hex.
const FRESH_WINDOW_PREFIX: &str = "device-w";

pub fn fresh_window_slot() -> String {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    let id = uuid::Uuid::new_v4();
    format!(
        "{FRESH_WINDOW_PREFIX}{}",
        URL_SAFE_NO_PAD.encode(&id.as_bytes()[..11])
    )
}

fn is_fresh_window_slot(slot: &str) -> bool {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    slot.strip_prefix(FRESH_WINDOW_PREFIX)
        .is_some_and(|suffix| suffix.len() == 15 && URL_SAFE_NO_PAD.decode(suffix).is_ok())
}

pub struct Cleanup;
impl Drop for Cleanup {
    fn drop(&mut self) {
        registry().close_all();
    }
}

/// A shutdown wakes every descriptor waiter without an idle polling timer.
struct Cancellation {
    flag: std::sync::atomic::AtomicBool,
    reader: UnixStream,
    writer: UnixStream,
}
impl Cancellation {
    fn new() -> io::Result<Self> {
        let (reader, writer) = UnixStream::pair()?;
        Ok(Self {
            flag: std::sync::atomic::AtomicBool::new(false),
            reader,
            writer,
        })
    }
    fn is_cancelled(&self) -> bool {
        self.flag.load(std::sync::atomic::Ordering::Acquire)
    }
    fn cancel(&self) {
        self.flag.store(true, std::sync::atomic::Ordering::Release);
        let _ = self.writer.shutdown(std::net::Shutdown::Both);
    }
}
/// Workers retain their transport resources, never the context/Bridge owner.
/// This prevents a cycle from making cancellation depend on process exit.
struct Transport {
    device: Device,
    carrier: Arc<dyn Carrier>,
    no_start: bool,
    directory: PathBuf,
    pool: Arc<Mutex<Vec<Master>>>,
    paused: Mutex<Option<Instant>>,
    accept_error: Mutex<Option<String>>,
    /// The newest stream's progress: the one a caller that just connected
    /// waits on.
    stream: Mutex<Option<Arc<StreamStatus>>>,
    cancelled: Cancellation,
}
impl Transport {
    fn newest_stream(&self) -> Option<Arc<StreamStatus>> {
        self.stream
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn begin_stream(
        &self,
        control: Option<&str>,
        peer_reached: bool,
        carrier: CarrierDiagnostics,
    ) -> Arc<StreamStatus> {
        let status = Arc::new(StreamStatus::new(control, peer_reached, carrier));
        *self.stream.lock().unwrap_or_else(|p| p.into_inner()) = Some(status.clone());
        status
    }
}

impl Drop for Transport {
    fn drop(&mut self) {
        self.carrier.close_bridge(self);
        let _ = fs::remove_file(self.directory.join("daemon.sock"));
        let _ = fs::remove_dir(&self.directory);
    }
}
struct Bridge {
    transport: Arc<Transport>,
    worker: Option<thread::JoinHandle<()>>,
}
impl Drop for Bridge {
    fn drop(&mut self) {
        self.transport.cancelled.cancel();
        if let Some(worker) = self.worker.take() {
            join_bounded(worker, MASTER_EXIT_TIMEOUT);
        }
    }
}
fn join_bounded<T>(worker: thread::JoinHandle<T>, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while !worker.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    if worker.is_finished() {
        let _ = worker.join();
    }
    // An OS operation that remains stuck cannot block the UI indefinitely.
    // Its worker still owns cancelled resources until it completes; another
    // context never reuses that private directory or master pool.
}

fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}
/// The device's executable as its shell should read it: `~/` names the
/// device user's home, which this computer cannot know, so the device's own
/// shell supplies it. A POSIX shell, fish and csh all read this form.
fn remote_executable(executable: &str) -> String {
    match executable.strip_prefix("~/") {
        Some(rest) => format!("\"$HOME\"/{}", quote(rest)),
        None => quote(executable),
    }
}
// Shared by the bridge and the install probe so they agree on whether the
// selected executable can be reached over SSH.
const FIND_REMOTE_CLI: &str = "find_cagents() { \
    if executable=$(command -v \"$1\" 2>/dev/null); then \
        printf '%s\\n' \"$executable\"; \
    elif [ \"$1\" = cagents ] && [ -n \"$HOME\" ] && \
        [ -f \"$HOME/.local/bin/cagents\" ] && [ -x \"$HOME/.local/bin/cagents\" ]; then \
        printf '%s\\n' \"$HOME/.local/bin/cagents\"; \
    else \
        return 1; \
    fi; \
}";

fn remote_cli_command(executable: &str, arguments: &str) -> String {
    if executable == DEFAULT_EXECUTABLE {
        // The remote user's shell may be fish or csh. Run the lookup in a
        // non-interactive POSIX shell and keep the remote PATH precedence.
        let script = format!(
            "{FIND_REMOTE_CLI}; executable=$(find_cagents cagents) || executable=cagents; exec \"$executable\" \"$@\""
        );
        format!("/bin/sh -c {} cagents {arguments}", quote(&script))
    } else {
        format!("{} {arguments}", remote_executable(executable))
    }
}

/// `ssh HOST EXECUTABLE ARGUMENTS` as a person would type it on this
/// computer. The device's shell, not this one, must read `~/`, and this
/// shell must not split or expand anything else, so those are quoted.
fn ssh_command_hint(host: &str, executable: &str, arguments: &str) -> String {
    let plain = |path: &str| {
        !path.is_empty()
            && path
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"/._-+".contains(&byte))
    };
    if plain(executable) {
        format!("ssh {host} {executable} {arguments}")
    } else if executable.strip_prefix("~/").is_some_and(plain) {
        format!("ssh {host} '{executable} {arguments}'")
    } else {
        format!(
            "ssh {host} {}",
            quote(&format!("{} {arguments}", remote_executable(executable)))
        )
    }
}
/// A per-connection stream's SSH: streams share an authenticated transport
/// through OpenSSH multiplexing. These options deliberately override the
/// user's own ControlMaster settings: a master cagents starts carries its
/// keepalives, is counted against `STREAMS_PER_MASTER`, and is one `Cleanup`
/// may stop. These masters, for devices whose cagents predates multiplexed
/// sessions, are private to this process rather than shared between cagents
/// processes, so closing the window or finishing a command leaves no usable
/// transport behind. A multiplexed session's master is shared instead; see
/// [`session_ssh`].
fn ssh(control: Option<&str>) -> Command {
    let mut command = plain_ssh();
    if let Some(control) = control {
        command.args([
            "-o",
            "ControlMaster=auto",
            "-o",
            &format!("ControlPath={control}"),
            "-o",
            &format!("ControlPersist={MASTER_PERSIST_SECONDS}"),
        ]);
    }
    command
}
/// A multiplexed session's SSH, by its `route`: through the master every
/// cagents process of this user and instance shares for its destination
/// (`shared_ssh`), or on its own. A session that leads becomes that master
/// when none listens, and keeps only a client of it: OpenSSH detaches the
/// master, which ends `SHARED_MASTER_PERSIST_SECONDS` after its last session
/// and is never told to exit by cagents. A session that joins only rides a
/// master that listens. One on its own adds no control options, so the
/// user's own multiplexing applies, as it did before masters were shared.
fn session_ssh(route: &shared_ssh::Route) -> Command {
    use shared_ssh::Route;
    let mut command = match route {
        Route::Lead(_) => shared_ssh::scope::ssh(),
        Route::Join(_) | Route::Alone => Command::new("ssh"),
    };
    ssh_options(&mut command);
    match route {
        Route::Lead(master) => command.args([
            "-o",
            "ControlMaster=auto",
            "-o",
            &format!("ControlPath={}", master.control),
            "-o",
            &format!(
                "ControlPersist={}",
                shared_ssh::SHARED_MASTER_PERSIST_SECONDS
            ),
        ]),
        Route::Join(master) => command.args([
            "-o",
            "ControlMaster=no",
            "-o",
            &format!("ControlPath={}", master.control),
        ]),
        Route::Alone => &mut command,
    };
    command
}
fn plain_ssh() -> Command {
    let mut command = Command::new("ssh");
    ssh_options(&mut command);
    command
}
fn ssh_options(command: &mut Command) {
    // A session's capability is this computer's alone; on the device it
    // proves itself through a link instead. A `SendEnv` must not carry it.
    command.env_remove(crate::agent_execution::AUTHORITY_ENV);
    command.args([
        "-T",
        "-o",
        "BatchMode=yes",
        "-o",
        "ConnectTimeout=15",
        "-o",
        "ServerAliveInterval=15",
        "-o",
        "ServerAliveCountMax=3",
    ]);
}
fn bridge_command(transport: &Transport, control: Option<&str>) -> Command {
    let mut command = ssh(control);
    command.args(["--", &transport.device.host]);
    let arguments = if transport.no_start {
        "--no-start daemon bridge"
    } else {
        "daemon bridge"
    };
    command.arg(remote_cli_command(&transport.device.executable, arguments));
    command
}
/// The control socket of one master, or `None` where SSH could not use it:
/// OpenSSH binds a 17-byte temporary suffix within the socket address limit and
/// reads the option as a configuration line with its own quoting and `%` tokens.
fn control_path(directory: &Path, master: usize) -> Option<String> {
    usable_control_path(&directory.join(format!("ssh-{master}")))
}
/// `path` as a `ControlPath`, under the rules [`control_path`] gives.
fn usable_control_path(path: &Path) -> Option<String> {
    let path = path.to_str()?.to_owned();
    // SAFETY: sockaddr_un is plain data for which all-zero bytes are valid.
    let limit = unsafe { std::mem::zeroed::<libc::sockaddr_un>() }
        .sun_path
        .len();
    (path.len() + 17 < limit
        && path
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"/._-".contains(&c)))
    .then_some(path)
}
#[derive(Default)]
struct Master {
    streams: usize,
    /// Held while the first stream authenticates, so a burst shares its handshake.
    starting: Arc<Mutex<()>>,
}
/// One stream's place on the least-numbered master with room for it.
struct Slot {
    index: usize,
    pool: Arc<Mutex<Vec<Master>>>,
}
impl Slot {
    fn acquire(pool: &Arc<Mutex<Vec<Master>>>) -> (Self, Arc<Mutex<()>>) {
        let mut masters = pool.lock().unwrap_or_else(|poison| poison.into_inner());
        let index = masters
            .iter()
            .position(|master| master.streams < STREAMS_PER_MASTER)
            .unwrap_or_else(|| {
                masters.push(Master::default());
                masters.len() - 1
            });
        masters[index].streams += 1;
        (
            Self {
                index,
                pool: pool.clone(),
            },
            masters[index].starting.clone(),
        )
    }
}
impl Drop for Slot {
    fn drop(&mut self) {
        self.pool.lock().unwrap_or_else(|p| p.into_inner())[self.index].streams -= 1;
    }
}
/// Each process owns its private local proxy. No exported socket is trusted by
/// UID alone across hosts: the control sockets stay on this host in private
/// directories of the instance's runtime directory, the proxy's beside it and
/// the masters shared between this user's processes in `ssh/`, and grant only
/// the SSH access their owner already has.
pub fn socket_path() -> io::Result<Option<PathBuf>> {
    socket_path_with_policy(bridge_no_start())
}

fn bridge_no_start() -> bool {
    primary_context().is_some_and(|context| context.no_start) || process_no_start()
}

/// Whether ordinary work through `context` may not start its daemon.
fn context_no_start(context: &ConnectionContext) -> bool {
    context.no_start || process_no_start()
}

fn process_no_start() -> bool {
    crate::control::daemon_autostart_disabled()
        || crate::instance::window_restore_policy()
            == crate::instance::WindowRestorePolicy::ExistingOnly
}

/// Whether work nobody asked for, such as restoring this window's panes, may
/// start its daemon or device bridge.
pub fn unattended_start_allowed() -> bool {
    registry().primary().unattended_start_allowed()
}

/// An issued initial pane keeps its read-only transport even after the
/// window's startup gate has finished and new operations use autostart.
pub(crate) fn existing_socket_path() -> io::Result<Option<PathBuf>> {
    socket_path_with_policy(true)
}

fn socket_path_with_policy(no_start: bool) -> io::Result<Option<PathBuf>> {
    primary_context()
        .map(|context| context.socket_path_with_policy(no_start))
        .transpose()
}
impl ConnectionContext {
    #[cfg(test)]
    fn socket_path(&self) -> io::Result<PathBuf> {
        self.socket_path_with_policy(bridge_no_start())
    }

    fn socket_path_with_policy(&self, no_start: bool) -> io::Result<PathBuf> {
        self.socket_path_in(no_start, || {
            Ok(crate::instance::runtime_directory()?.join(crate::instance::runtime_subdirectory()))
        })
    }

    fn socket_path_in(
        &self,
        no_start: bool,
        runtime: impl FnOnce() -> io::Result<PathBuf>,
    ) -> io::Result<PathBuf> {
        let no_start = self.no_start || no_start;
        let mut bridges = self.bridges.lock().unwrap_or_else(|p| p.into_inner());
        let bridge = &mut bridges[usize::from(no_start)];
        if self.closed.load(std::sync::atomic::Ordering::Acquire) {
            return Err(io::Error::other("device connection is closed"));
        }
        evict_stopped(bridge);
        if let Some(bridge) = bridge.as_ref() {
            return Ok(bridge.transport.directory.join("daemon.sock"));
        }
        let runtime = runtime()?;
        crate::secure_file::prepare_private_directory(&runtime)?;
        let token = uuid::Uuid::new_v4().simple().to_string();
        let directory = runtime.join(format!("device-{}", &token[..12]));
        let cancelled = Cancellation::new()?;
        fs::create_dir(&directory)?;
        self.directories
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(directory.clone());
        let transport = Arc::new(Transport {
            device: self.device.clone(),
            carrier: self.carrier.clone(),
            no_start,
            directory,
            pool: Arc::new(Mutex::new(Vec::new())),
            paused: Mutex::new(None),
            accept_error: Mutex::new(None),
            stream: Mutex::new(None),
            cancelled,
        });
        fs::set_permissions(&transport.directory, fs::Permissions::from_mode(0o700))?;
        let path = transport.directory.join("daemon.sock");
        let listener = crate::descriptor::bind(&path)?;
        listener.set_nonblocking(true)?;
        let owned = transport.clone();
        let worker = thread::Builder::new()
            .name("cagents-device-bridge".into())
            .spawn(move || run_bridge(listener, owned))?;
        *bridge = Some(Bridge {
            transport,
            worker: Some(worker),
        });
        Ok(path)
    }
}
/// Forgets a bridge whose worker has stopped, so the next connection builds
/// another rather than being sent to a socket nothing accepts on.
fn evict_stopped(bridge: &mut Option<Bridge>) {
    if bridge.as_ref().is_some_and(|bridge| {
        bridge.transport.cancelled.is_cancelled()
            || bridge
                .worker
                .as_ref()
                .is_some_and(thread::JoinHandle::is_finished)
    }) {
        drop(bridge.take());
    }
}
/// Accept errors that pass on their own: the process or system is out of
/// descriptors or memory for the moment, or a client gave up while queued.
fn transient_accept_error(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM | libc::ECONNABORTED)
    )
}
/// The longest a bridge waits before accepting again after a transient error.
const ACCEPT_BACKOFF_LIMIT: Duration = Duration::from_secs(1);
fn record_bridge_error(transport: &Transport, error: &io::Error) {
    *transport
        .accept_error
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = Some(format!(
        "the local bridge could not accept a connection: {error}"
    ));
}
fn run_bridge(listener: UnixListener, transport: Arc<Transport>) {
    run_bridge_with(listener, transport, crate::descriptor::accept);
}
fn run_bridge_with(
    listener: UnixListener,
    transport: Arc<Transport>,
    accept: impl FnMut(&UnixListener) -> io::Result<(UnixStream, std::os::unix::net::SocketAddr)>,
) {
    multiplex::run(listener, transport, accept);
}
/// Spawn one stream. When its master is not listening this stream becomes it
/// (`ControlMaster=auto`, which also reconnects alone past a stale, unresponsive
/// or full master); later streams wait for that socket instead of racing it.
/// Killing a stream never stops the master, which OpenSSH detaches. Connecting
/// to the control socket and hanging up is how liveness is read without a
/// process per stream; the master discards such a client.
fn master_listening(path: &str) -> bool {
    crate::control::connect_control_socket(Path::new(path), Duration::from_millis(5)).is_ok()
}

fn spawn_stream(
    transport: &Arc<Transport>,
    control: Option<&str>,
    starting: &Mutex<()>,
    stream: UnixStream,
) -> io::Result<Forwarding> {
    let device = &transport.device;
    let (_starting, waited) = if control.is_some() {
        match starting.try_lock() {
            Ok(guard) => (Some(guard), false),
            Err(TryLockError::Poisoned(poison)) => (Some(poison.into_inner()), false),
            Err(TryLockError::WouldBlock) => {
                (Some(lock_starting(starting, &transport.cancelled)?), true)
            }
        }
    } else {
        (None, false)
    };
    if transport.cancelled.is_cancelled() {
        return Err(io::Error::other("device connection is closed"));
    }
    let listening = || control.is_some_and(master_listening);
    let logged_in = listening();
    let cold = control.is_some() && !logged_in;
    let status = transport.begin_stream(control, logged_in, CarrierDiagnostics::Ssh);
    // Forward immediately, even while the first stream coordinates startup.
    // SSH can successfully run the bridge without publishing a master socket;
    // waiting here before forwarding would expire the daemon's handshake.
    let mut forwarding = bridge_command(transport, control)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .and_then(|child| Forwarding::start(child, stream, Some(transport.clone()), status.clone()))
        .inspect_err(|error| {
            status
                .failure
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .diagnostic = Some(format!("Could not start SSH to {}: {error}", device.host));
            status
                .awaiting
                .store(false, std::sync::atomic::Ordering::Release);
        })?;
    // A stream that waited through a failed start must not make the rest queue
    // behind its own attempt; they fail or connect in parallel as before.
    let deadline = Instant::now() + MASTER_START_TIMEOUT;
    while !transport.cancelled.is_cancelled()
        && cold
        && !waited
        && !listening()
        && !forwarding
            .status
            .answered
            .load(std::sync::atomic::Ordering::Acquire)
        && !forwarding
            .downstream
            .as_ref()
            .is_some_and(thread::JoinHandle::is_finished)
        && matches!(forwarding.child.try_wait(), Ok(None))
    {
        if Instant::now() >= deadline {
            tracing::warn!(
                device = device.name,
                "SSH did not share a connection in time; connecting separately for now"
            );
            *transport
                .paused
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()) =
                Some(Instant::now() + MULTIPLEX_RETRY);
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    // A master this stream started listens once SSH has logged in, so the
    // device was reached even if a slow login keeps cagents from starting.
    if cold && listening() {
        forwarding.status.reach(Reached::PeerReached);
    }
    if cold
        && !listening()
        && forwarding
            .status
            .answered
            .load(std::sync::atomic::Ordering::Acquire)
    {
        // Successful remote output proves authentication and remote startup
        // finished. A master would already have published its socket, so this
        // is a functional separate connection rather than a slow master.
        *transport
            .paused
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = Some(Instant::now() + MULTIPLEX_RETRY);
    }
    Ok(forwarding)
}

/// Owns the transport and every pipe worker, including during partial setup.
/// Shutdown wakes local readers, reaps the child, and cancels diagnostics that
/// a detached SSH master might otherwise keep open after its stream ends.
struct Forwarding {
    child: std::process::Child,
    stream: UnixStream,
    upstream: Option<thread::JoinHandle<io::Result<u64>>>,
    downstream: Option<thread::JoinHandle<io::Result<u64>>>,
    diagnostics: Option<thread::JoinHandle<ForwardingDiagnostics>>,
    stop_diagnostics: Arc<Cancellation>,
    status: Arc<StreamStatus>,
    settled: bool,
    caller_abandoned: bool,
    transport: Option<Arc<Transport>>,
}
impl Forwarding {
    fn start(
        mut child: std::process::Child,
        stream: UnixStream,
        transport: Option<Arc<Transport>>,
        status: Arc<StreamStatus>,
    ) -> io::Result<Self> {
        let stop = match Cancellation::new() {
            Ok(stop) => Arc::new(stop),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error);
            }
        };
        let mut forwarding = Self {
            child,
            stream,
            upstream: None,
            downstream: None,
            diagnostics: None,
            stop_diagnostics: stop,
            status,
            settled: false,
            caller_abandoned: false,
            transport,
        };
        let mut input = forwarding
            .child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("SSH stdin unavailable"))?;
        let mut output = forwarding
            .child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("SSH stdout unavailable"))?;
        let stderr = forwarding
            .child
            .stderr
            .take()
            .ok_or_else(|| io::Error::other("SSH stderr unavailable"))?;
        // Pipe and socket copies must observe cancellation even when a peer
        // stops reading or a detached master retains a pipe descriptor.
        nonblocking(&input)?;
        nonblocking(&output)?;
        nonblocking(&stderr)?;
        forwarding.stream.set_nonblocking(true)?;
        let mut reader = forwarding.stream.try_clone()?;
        let mut writer = forwarding.stream.try_clone()?;
        let stop = forwarding.stop_diagnostics.clone();
        let transport = forwarding.transport.clone();
        forwarding.upstream = Some(
            thread::Builder::new()
                .name("cagents-device-input".into())
                .spawn(move || {
                    copy_transport(&mut reader, &mut input, &stop, transport.as_deref(), None)
                })?,
        );
        let status = forwarding.status.clone();
        let stop = forwarding.stop_diagnostics.clone();
        let transport = forwarding.transport.clone();
        forwarding.downstream = Some(
            thread::Builder::new()
                .name("cagents-device-output".into())
                .spawn(move || {
                    copy_transport(
                        &mut output,
                        &mut writer,
                        &stop,
                        transport.as_deref(),
                        Some(&status),
                    )
                })?,
        );
        let stop = forwarding.stop_diagnostics.clone();
        let status = forwarding.status.clone();
        forwarding.diagnostics = Some(
            thread::Builder::new()
                .name("cagents-device-stderr".into())
                .spawn(move || capture_diagnostics(stderr, &stop, &status))?,
        );
        Ok(forwarding)
    }

    fn finish(mut self, device: &Device) -> io::Result<()> {
        let result = self
            .downstream
            .take()
            .expect("forwarding output started")
            .join()
            .unwrap_or_else(|_| Err(io::Error::other("SSH output worker panicked")));
        if result.as_ref().is_err_and(output_peer_closed) {
            self.caller_abandoned = true;
            // Dropping the forwarding guard ends this SSH session even if the
            // remote command is waiting for a daemon reply. A mux master can
            // keep serving the other sessions.
            return Ok(());
        }
        // EOF and copy failure must wake the input worker before waiting for
        // the child, whose remote command may itself be waiting for stdin EOF.
        // Wake the input copier (and remote stdin) while retaining our output
        // half until the child's typed failure is recorded. A caller seeing EOF
        // can then classify absence without racing the SSH teardown worker.
        let _ = self.stream.shutdown(std::net::Shutdown::Read);
        if result.is_err() {
            let _ = self.child.kill();
        }
        let deadline = Instant::now() + MASTER_EXIT_TIMEOUT;
        let status = loop {
            if let Some(status) = self.child.try_wait()? {
                break status;
            }
            if Instant::now() >= deadline
                || self
                    .transport
                    .as_ref()
                    .is_some_and(|transport| transport.cancelled.is_cancelled())
            {
                let _ = self.child.kill();
                break self.child.wait()?;
            }
            thread::sleep(Duration::from_millis(5));
        };
        self.settled = true;
        self.stop_diagnostics.cancel();
        let detail = self
            .diagnostics
            .take()
            .expect("forwarding diagnostics started")
            .join()
            .unwrap_or_default();
        if !status.success()
            && let Some(transport) = &self.transport
            && !transport.cancelled.is_cancelled()
        {
            self.status.observe_login();
            let before_reach = !detail.daemon_absent
                && self.status.reached().is_none()
                && !self
                    .status
                    .answered
                    .load(std::sync::atomic::Ordering::Acquire);
            let (unreachable, diagnostic) =
                ssh_exit_diagnostics(&device.host, status, &detail, before_reach);
            *self
                .status
                .failure
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = StreamFailure {
                unreachable,
                daemon_missing: status.code() == Some(i32::from(BRIDGE_ABSENT_EXIT))
                    && detail.daemon_absent,
                held_lease_daemon_present: (status.code()
                    == Some(i32::from(BRIDGE_TRANSITION_EXIT))
                    && detail.daemon_transitioning)
                    .then_some(!detail.reservation_only),
                old_cli: transport.no_start
                    && status.code() == Some(2)
                    && self.status.reached() != Some(Reached::BridgeStarted)
                    && detail.text.lines().chain(detail.tail.lines()).any(|line| {
                        line.trim_start()
                            .starts_with("error: unexpected argument '--no-start'")
                    }),
                diagnostic: Some(diagnostic),
            };
        }
        self.status
            .awaiting
            .store(false, std::sync::atomic::Ordering::Release);
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
        result.map(|_| ())
    }
}
impl Drop for Forwarding {
    fn drop(&mut self) {
        if !self.caller_abandoned {
            self.status
                .awaiting
                .store(false, std::sync::atomic::Ordering::Release);
        }
        self.stop_diagnostics.cancel();
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
        if !self.settled {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        self.stop_diagnostics.cancel();
        if let Some(worker) = self.upstream.take() {
            let _ = worker.join();
        }
        if let Some(worker) = self.downstream.take() {
            let _ = worker.join();
        }
        if let Some(worker) = self.diagnostics.take() {
            let _ = worker.join();
        }
    }
}

fn nonblocking(fd: &impl std::os::fd::AsRawFd) -> io::Result<()> {
    // SAFETY: the caller owns a live descriptor; preserve its existing flags.
    let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
    if flags < 0
        || unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
    {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
fn wait_transport_io(
    fd: BorrowedFd<'_>,
    events: libc::c_short,
    stop: Option<&Cancellation>,
    transport: Option<&Transport>,
    output: Option<&OutputHangup>,
) -> io::Result<()> {
    let descriptor = |fd, events| libc::pollfd {
        fd,
        events,
        revents: 0,
    };
    let cancellation_fd = |stop: Option<&Cancellation>| {
        descriptor(
            stop.map_or(-1, |stop| stop.reader.as_raw_fd()),
            libc::POLLIN,
        )
    };
    let mut descriptors = [
        descriptor(fd.as_raw_fd(), events),
        cancellation_fd(stop),
        cancellation_fd(transport.map(|transport| &transport.cancelled)),
        output.map_or_else(|| descriptor(-1, 0), OutputHangup::descriptor),
    ];
    loop {
        if stop.is_some_and(Cancellation::is_cancelled)
            || transport.is_some_and(|transport| transport.cancelled.is_cancelled())
        {
            return Ok(());
        }
        // SAFETY: every descriptor stays owned for this poll. A negative
        // descriptor disables its slot.
        if unsafe {
            libc::poll(
                descriptors.as_mut_ptr(),
                descriptors.len() as libc::nfds_t,
                -1,
            )
        } < 0
        {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
            continue;
        }
        if let Some(output) = output
            && output.closed(descriptors[3].revents)?
        {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        if descriptors[..3].iter().any(|fd| fd.revents != 0) {
            return Ok(());
        }
        // A Darwin output watch can also report ordinary write readiness.
    }
}

fn output_peer_closed(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
    )
}

fn copy_transport(
    reader: &mut (impl io::Read + AsFd),
    writer: &mut (impl io::Write + AsFd),
    stop: &Cancellation,
    transport: Option<&Transport>,
    answered: Option<&StreamStatus>,
) -> io::Result<u64> {
    use std::sync::atomic::Ordering;
    let cancelled = || {
        stop.is_cancelled() || transport.is_some_and(|transport| transport.cancelled.is_cancelled())
    };
    // Only the reply copier watches its output peer. The input copier
    // forwards the caller's write-half close by closing SSH stdin.
    let output = answered
        .map(|_| OutputHangup::new(writer.as_fd()))
        .transpose()?;
    let mut buffer = [0u8; 64 * 1024];
    let mut total = 0;
    while !cancelled() {
        let count = match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                wait_transport_io(
                    reader.as_fd(),
                    libc::POLLIN,
                    Some(stop),
                    transport,
                    output.as_ref(),
                )?;
                continue;
            }
            Err(error) => return Err(error),
        };
        // Before passing it on, so whoever reads it already sees the device
        // as having answered.
        if let Some(status) = answered {
            status.answered.store(true, Ordering::Release);
            status.awaiting.store(false, Ordering::Release);
        }
        let mut offset = 0;
        while offset < count && !cancelled() {
            match writer.write(&buffer[offset..count]) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(written) => offset += written,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    wait_transport_io(writer.as_fd(), libc::POLLOUT, Some(stop), transport, None)?;
                }
                Err(error) => return Err(error),
            }
        }
        total += offset as u64;
        if offset < count {
            break;
        }
        writer.flush()?;
    }
    Ok(total)
}

#[derive(Default)]
struct ForwardingDiagnostics {
    text: String,
    /// The end of what SSH wrote, where its own error is, however much a
    /// login banner printed before it.
    tail: String,
    daemon_absent: bool,
    daemon_transitioning: bool,
    reservation_only: bool,
}

/// Matches a complete receipt line independently of captured stderr length.
struct Receipt {
    marker: &'static [u8],
    progress: Option<usize>,
    seen: bool,
}

impl Receipt {
    fn new(marker: &'static str) -> Self {
        Self {
            marker: marker.as_bytes(),
            progress: Some(0),
            seen: false,
        }
    }

    fn push(&mut self, byte: u8) {
        if byte == b'\n' {
            self.seen = self.complete();
            self.progress = Some(0);
        } else {
            self.progress = self.progress.and_then(|position| {
                (self.marker.get(position) == Some(&byte)).then_some(position + 1)
            });
        }
    }

    fn complete(&self) -> bool {
        self.seen || self.progress == Some(self.marker.len())
    }
}

/// How much of the end of SSH's stderr is kept for its own error.
const DIAGNOSTIC_TAIL: usize = 512;
fn capture_diagnostics(
    stderr: impl io::Read + AsFd,
    stop: &Cancellation,
    status: &StreamStatus,
) -> ForwardingDiagnostics {
    capture_observed_diagnostics(stderr, stop, status, &mut |_| {})
}
/// What SSH's stderr has shown so far, as it arrives.
struct Observed<'a> {
    /// The device's login receipt arrived.
    logged_in: bool,
    /// The end of what SSH wrote, as kept for its own error.
    tail: &'a [u8],
}
/// [`capture_diagnostics`], telling `observe` after each read.
fn capture_observed_diagnostics(
    mut stderr: impl io::Read + AsFd,
    stop: &Cancellation,
    status: &StreamStatus,
    observe: &mut dyn FnMut(Observed<'_>),
) -> ForwardingDiagnostics {
    let mut captured = Vec::new();
    let mut tail = std::collections::VecDeque::with_capacity(DIAGNOSTIC_TAIL);
    let mut chunk = [0u8; 1024];
    let mut absent = Receipt::new(BRIDGE_ABSENT_MARKER);
    let mut transitioning = Receipt::new(BRIDGE_TRANSITION_MARKER);
    let mut reservation = Receipt::new(BRIDGE_RESERVATION_MARKER);
    let mut login = Receipt::new(BRIDGE_LOGIN_MARKER);
    let mut started = Receipt::new(BRIDGE_STARTED_MARKER);
    let ssh = matches!(status.carrier(), CarrierDiagnostics::Ssh);
    let mut cancelled_bytes = 0usize;
    loop {
        // A WouldBlock can precede the child's final write and exit. Sample
        // cancellation before reading so that a concurrent shutdown cannot
        // make us treat that earlier WouldBlock as a completed drain.
        let cancelled_before_read = stop.is_cancelled();
        match stderr.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => {
                let remaining = 4096usize.saturating_sub(captured.len());
                captured.extend_from_slice(&chunk[..count.min(remaining)]);
                let start = count.saturating_sub(DIAGNOSTIC_TAIL);
                let overflow = (tail.len() + count - start).saturating_sub(DIAGNOSTIC_TAIL);
                tail.drain(..overflow);
                tail.extend(&chunk[start..count]);
                // Parse the receipt independently of the bounded diagnostic
                // prefix, including markers split across pipe reads.
                let (had_login, had_start) = (login.seen, started.seen);
                for &byte in &chunk[..count] {
                    absent.push(byte);
                    transitioning.push(byte);
                    reservation.push(byte);
                    login.push(byte);
                    started.push(byte);
                }
                if ssh && !had_login && login.seen {
                    status.reach(Reached::PeerReached);
                }
                if ssh && !had_start && started.seen {
                    status.reach(Reached::BridgeStarted);
                }
                observe(Observed {
                    logged_in: login.seen,
                    tail: tail.make_contiguous(),
                });
                // Drain available bytes after settlement, but a persistent SSH
                // master retaining a busy descriptor cannot prevent teardown.
                if stop.is_cancelled() {
                    cancelled_bytes = cancelled_bytes.saturating_add(count);
                    if cancelled_bytes >= 64 * 1024 {
                        break;
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                if cancelled_before_read {
                    break;
                }
                if wait_transport_io(stderr.as_fd(), libc::POLLIN, Some(stop), None, None).is_err()
                    && !stop.is_cancelled()
                {
                    break;
                }
                // On cancellation try one final nonblocking drain: data and
                // cancellation may become ready in the same scheduling slice.
            }
            Err(_) => break,
        }
    }
    if ssh {
        if started.complete() {
            status.reach(Reached::BridgeStarted);
        } else if login.complete() {
            status.reach(Reached::PeerReached);
        }
    }
    // These receipts are for this computer, not part of what went wrong.
    let without_receipt = |text: std::borrow::Cow<'_, str>| {
        text.lines()
            .filter(|line| {
                !matches!(
                    line.trim(),
                    BRIDGE_LOGIN_MARKER
                        | BRIDGE_STARTED_MARKER
                        | BRIDGE_TRANSITION_MARKER
                        | BRIDGE_RESERVATION_MARKER
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
            .trim()
            .to_owned()
    };
    ForwardingDiagnostics {
        text: without_receipt(String::from_utf8_lossy(&captured)),
        tail: without_receipt(String::from_utf8_lossy(tail.make_contiguous())),
        daemon_absent: absent.complete(),
        daemon_transitioning: transitioning.complete(),
        reservation_only: reservation.complete(),
    }
}

fn lock_starting<'a>(
    starting: &'a Mutex<()>,
    cancelled: &Cancellation,
) -> io::Result<std::sync::MutexGuard<'a, ()>> {
    loop {
        if cancelled.is_cancelled() {
            return Err(io::Error::other("device connection is closed"));
        }
        match starting.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(TryLockError::Poisoned(p)) => return Ok(p.into_inner()),
            Err(TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(5)),
        }
    }
}
fn forward(transport: &Arc<Transport>, stream: UnixStream) -> io::Result<()> {
    let (slot, starting) = Slot::acquire(&transport.pool);
    let paused = transport
        .paused
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .is_some_and(|until| Instant::now() < until);
    let control = control_path(&transport.directory, slot.index)
        .filter(|path| !paused || master_listening(path));
    spawn_stream(transport, control.as_deref(), &starting, stream)?.finish(&transport.device)
}
/// What every daemon bridge does before it serves: refuse an agent's shell
/// and a bridge to another device, give an SSH login the runtime directory
/// it lacks, and find the daemon, starting it unless `--no-start` says not
/// to. Returns the daemon's socket.
#[doc(hidden)]
pub fn bridge_socket() -> io::Result<PathBuf> {
    bridge_preflight()?;
    bridge_daemon_socket()
}

/// What a bridge checks once, before it serves any connection.
fn bridge_preflight() -> io::Result<()> {
    if std::env::var_os(crate::agent_execution::AUTHORITY_ENV).is_some() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "A daemon bridge requires your own terminal",
        ));
    }
    if is_remote() {
        return Err(io::Error::other(
            "a daemon bridge cannot target another device",
        ));
    }
    // Darwin always resolves its own runtime directory; see
    // `instance::runtime_base`.
    #[cfg(target_os = "linux")]
    if std::env::var_os("XDG_RUNTIME_DIR").is_none() {
        use std::os::unix::process::CommandExt;
        // SSH sessions often lack the login session's runtime variable.
        // Re-exec with a child environment instead of mutating the process
        // environment while other library threads may be running.
        let directory = bridge_runtime_directory(std::path::Path::new("/run/user"), unsafe {
            libc::geteuid()
        })?;
        let mut command = Command::new(std::env::current_exe()?);
        // Started by the same name, so a multiplexed bridge still sees an
        // upgrade that repoints the link it was invoked through.
        if let Some(name) = std::env::args_os().next() {
            command.arg0(name);
        }
        return Err(command
            .args(std::env::args_os().skip(1))
            .env("XDG_RUNTIME_DIR", directory)
            .exec());
    }
    Ok(())
}

/// The device's daemon socket for one bridged connection, starting the
/// daemon unless `--no-start` says not to.
fn bridge_daemon_socket() -> io::Result<PathBuf> {
    if crate::control::daemon_autostart_disabled() {
        crate::terminal::ipc::daemon_socket_path()
    } else {
        crate::terminal::ensure_daemon_ready().map_err(io::Error::other)
    }
}

/// Runs on the selected host through SSH. stdout contains only framed protocol
/// bytes; diagnostics stay on stderr. EOF detaches the UI, leaving jobs alive.
pub fn serve_stdio() -> io::Result<()> {
    bridge_preflight()?;
    let stream = connect_bridged_daemon()?;
    // A single reader owns stdin. Use an unbuffered handle so a readiness
    // check cannot block while stdio still has bytes buffered in userspace.
    let stdin = fs::File::from(io::stdin().as_fd().try_clone_to_owned()?);
    relay_stdio(stream, stdin, &mut io::stdout().lock())
}

/// Every daemon connection the computer that started this makes, over this
/// one SSH session: `cagents daemon bridge --multiplex`.
pub fn serve_multiplexed() -> io::Result<()> {
    multiplex::serve_stdio()
}

/// Connects one bridged connection to the device's daemon. A daemon that is
/// absent or between owners is a typed error the bridge reports as such.
fn connect_bridged_daemon() -> io::Result<UnixStream> {
    let path = bridge_daemon_socket()?;
    let stream = match crate::control::connect_control_socket(&path, Duration::from_secs(5)) {
        Ok(stream) => stream,
        Err(error)
            if crate::control::daemon_autostart_disabled()
                && matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
        {
            if crate::daemon::HostLease::is_held_at(&path).map_err(io::Error::other)? {
                // Only a definitive answer can refine the legacy receipt.
                // A daemon starting up may not have published its PID yet.
                let reservation_only = crate::daemon::RuntimePaths::discover()
                    .and_then(|paths| crate::daemon::daemon_process_alive_at(&paths))
                    .is_ok_and(|present| !present);
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    DaemonTransitioning { reservation_only },
                ));
            }
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                DaemonNotRunning,
            ));
        }
        Err(error) => return Err(error),
    };
    Ok(stream)
}

fn relay_stdio(
    mut stream: UnixStream,
    mut stdin: impl io::Read + AsFd + Send + 'static,
    stdout: &mut (impl io::Write + AsFd),
) -> io::Result<()> {
    use std::net::Shutdown;

    // OpenSSH closes the stdout reader when the session is torn down. An
    // intentional stdin EOF only half-closes the daemon connection.
    let output = OutputHangup::new(stdout.as_fd())?;
    let stop = Arc::new(Cancellation::new()?);
    let input_stop = stop.clone();
    let mut upstream = stream.try_clone()?;
    let input = thread::Builder::new()
        .name("cagents-bridge-stdin".into())
        .spawn(move || {
            let result = copy_flushed(&mut stdin, &mut upstream, |stdin| {
                wait_transport_io(stdin.as_fd(), libc::POLLIN, Some(&input_stop), None, None)?;
                if input_stop.is_cancelled() {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                Ok(())
            });
            let _ = upstream.shutdown(if result.is_ok() {
                Shutdown::Write
            } else {
                Shutdown::Both
            });
        })?;
    let result = copy_flushed(&mut stream, stdout, |stream| {
        wait_transport_io(stream.as_fd(), libc::POLLIN, None, None, Some(&output))
    });
    // End the daemon connection before waiting on the input copier. Wake it
    // whether it is waiting on SSH input or on daemon socket backpressure.
    let _ = stream.shutdown(Shutdown::Both);
    stop.cancel();
    let _ = input.join();
    match result {
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        result => result.map(|_| ()),
    }
}

#[cfg(any(target_os = "linux", test))]
fn bridge_runtime_directory(base: &std::path::Path, uid: u32) -> io::Result<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let directory = base.join(uid.to_string());
    let metadata = fs::symlink_metadata(&directory).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!(
                "XDG_RUNTIME_DIR is missing and {} is unavailable: {error}",
                directory.display()
            ),
        )
    })?;
    if !metadata.is_dir() || metadata.uid() != uid || metadata.mode() & 0o777 != 0o700 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "XDG_RUNTIME_DIR is missing and {} must be an owned private directory with mode 0700",
                directory.display()
            ),
        ));
    }
    Ok(directory)
}

fn copy_flushed<R: io::Read>(
    reader: &mut R,
    writer: &mut impl io::Write,
    before_read: impl Fn(&R) -> io::Result<()>,
) -> io::Result<u64> {
    let mut buffer = [0u8; 64 * 1024];
    let mut total = 0;
    loop {
        before_read(reader)?;
        let count = match reader.read(&mut buffer) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if count == 0 {
            return Ok(total);
        }
        writer.write_all(&buffer[..count])?;
        // stdout's LineWriter must deliver binary frames without waiting for
        // a newline or the next request from the peer.
        writer.flush()?;
        total += count as u64;
    }
}

pub fn home() -> Option<&'static PathBuf> {
    primary_context().and_then(|context| context.home.get())
}
pub fn shell() -> Option<&'static str> {
    primary_context()
        .and_then(|context| context.shell.get())
        .map(String::as_str)
}
pub fn prepare() -> io::Result<()> {
    if !is_remote() {
        return Ok(());
    }
    match crate::device_service::request_refusable(crate::device_service::Operation::Home) {
        Ok(crate::device_service::Reply::Home {
            path,
            shell,
            environment,
        }) => {
            let _ = primary_context().unwrap().home.set(path);
            let _ = primary_context().unwrap().environment.set(environment);
            let _ = primary_context().unwrap().shell.set(shell);
            Ok(())
        }
        Ok(_) => Err(io::Error::other(
            "remote daemon returned an unexpected device identity",
        )),
        // The device answered: SSH and the daemon are fine, and the reason
        // is the answer.
        Err(crate::device_service::Failure::Refused(message)) => {
            Err(io::Error::new(io::ErrorKind::PermissionDenied, message))
        }
        Err(crate::device_service::Failure::Incompatible(actual)) => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            Incompatible {
                device: selected().unwrap().name.clone(),
                actual,
            },
        )),
        Err(crate::device_service::Failure::Failed(error)) => {
            let transport = selected_transport(bridge_no_start());
            let stream = transport
                .as_ref()
                .and_then(|transport| transport.newest_stream());
            let failure = stream
                .as_ref()
                .map(|stream| stream.failure())
                .unwrap_or_default();
            if failure.daemon_missing {
                return Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    DaemonNotRunning,
                ));
            }
            let context = primary_context().expect("selected remote device");
            let (silence, carrier) = stream.as_ref().map_or_else(
                || (None, context.carrier.diagnostics()),
                |stream| stream.assess(&failure),
            );
            let diagnostic = match &stream {
                Some(_) => failure.diagnostic(carrier),
                // A listener that never handed off the first connection
                // can still report its own accept failure.
                None => transport.and_then(|transport| {
                    transport
                        .accept_error
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .clone()
                }),
            };
            Err(failed_request_error(
                &context.device,
                carrier,
                silence,
                &error,
                diagnostic,
            ))
        }
    }
}
/// What the first request established about how far the connection got.
fn failed_request_error(
    device: &Device,
    carrier: CarrierDiagnostics,
    silence: Option<Silence>,
    error: &str,
    diagnostic: Option<String>,
) -> io::Error {
    let recovery = carrier.recovery(device);
    match silence {
        Some(Silence::Unreachable(reason)) => io::Error::new(
            io::ErrorKind::HostUnreachable,
            Unreachable {
                device: device.name.clone(),
                reason,
                recovery,
                connection: carrier.connection(),
            },
        ),
        Some(Silence::Slow(reached)) => io::Error::new(
            io::ErrorKind::TimedOut,
            Unresponsive {
                device: device.name.clone(),
                reached,
                recovery,
                connection: carrier.connection(),
            },
        ),
        None => {
            io::Error::other(recovery.failed_request(&device.name, error, diagnostic.as_deref()))
        }
    }
}

#[cfg(any(feature = "ui", feature = "host"))]
pub fn environment(
    provider: crate::agent::Provider,
    persistable: bool,
) -> std::collections::BTreeMap<String, String> {
    if persistable {
        // An older device service may still report the session its daemon
        // was started inside, or its login's display and desktop; neither is
        // this conversation's to keep.
        primary_context()
            .and_then(|context| context.environment.get())
            .and_then(|environment| environment.get(&provider))
            .map(|environment| {
                environment
                    .iter()
                    .filter(|(name, _)| {
                        !crate::agent::is_session_variable(name)
                            && !crate::instance::GRAPHICAL_SESSION_VARIABLES
                                .contains(&name.as_str())
                    })
                    .map(|(name, value)| (name.clone(), value.clone()))
                    .collect()
            })
            .unwrap_or_default()
    } else {
        Default::default()
    }
}

/// Add one local connection profile. Provider credentials remain exclusively
/// with their daemon host.
/// Saving an identical profile again changes nothing; a name already used by
/// another connection is refused rather than repointed.
pub fn save(device: Device) -> io::Result<()> {
    save_to_path(&configuration_path()?, device)
}

// Profiles can be read through a symlink. Writers must lock the file they
// replace so that a symlink and a direct path share one read/modify/write lock.
fn configuration_target(path: &Path) -> io::Result<PathBuf> {
    match path.canonicalize() {
        Ok(target) => Ok(target),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(path.to_path_buf()),
        Err(error) => Err(error),
    }
}

fn configuration_directory(path: &Path) -> io::Result<&Path> {
    path.parent()
        .ok_or_else(|| io::Error::other("configuration has no parent directory"))
}

fn lock_configuration(path: &Path) -> io::Result<crate::instance::OwnedLock> {
    let directory = configuration_directory(path)?;
    crate::secure_file::prepare_private_directory(directory)?;
    crate::instance::owned_lock(&directory.join("devices.json.lock"), libc::LOCK_EX)
}

fn save_to_path(path: &Path, device: Device) -> io::Result<()> {
    validate(&device)?;
    let target = configuration_target(path)?;
    let path = target.as_path();
    // Other processes can save or bind profiles at the same time.
    let _lock = lock_configuration(path)?;
    let mut devices = read_devices(path)?;
    if let Some(existing) = devices
        .iter()
        .find(|saved| saved.device.name == device.name)
    {
        return if existing.device == device {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "That device name belongs to another connection. Use a new name.",
            ))
        };
    }
    devices.push(SavedDevice {
        device,
        carrier: None,
        device_id: None,
    });
    devices.sort_by(|a, b| a.device.name.cmp(&b.device.name));
    if devices.len() > MAX_DEVICES {
        return Err(io::Error::other(
            "cagents keeps at most 64 devices; remove one from devices.json before adding another.",
        ));
    }
    write_devices(path, devices)
}

/// Publishes a complete profile update while the caller holds the configuration lock.
fn write_devices(path: &Path, devices: Vec<SavedDevice>) -> io::Result<()> {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    let directory = configuration_directory(path)?;
    let document = Devices { devices };
    let mut bytes = serde_json::to_vec_pretty(&document).map_err(io::Error::other)?;
    bytes.push(b'\n');
    if bytes.len() > MAX_CONFIGURATION_BYTES {
        return Err(io::Error::other(
            "Saving this device would make devices.json larger than 64 KiB. Use a shorter SSH host or executable path.",
        ));
    }
    let temporary = directory.join(format!(".devices-{}.json", uuid::Uuid::new_v4().simple()));
    let result = (|| {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        fs::rename(&temporary, path)?;
        // Published: what this process names its devices by follows.
        remember_names(&document.devices);
        fs::File::open(directory)?.sync_all()
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_keeps_the_selected_primary_among_remote_endpoints() {
        let id = "b6fee368-3b3e-415a-b33b-5c271ed98ba6".parse().unwrap();
        let other = "6affbec6-604a-4dab-a8fe-ec78ba8ab341".parse().unwrap();
        let context = |name: &str, id| {
            ConnectionContext::with_binding(
                Device {
                    name: name.into(),
                    host: name.into(),
                    executable: "cagents".into(),
                },
                Some(identity::Binding::new(PathBuf::new(), id)),
            )
        };

        let local = DeviceRegistry::new();
        assert!(!local.primary().is_remote());
        assert!(local.primary().profile().is_none());
        assert_eq!(local.primary(), DeviceEndpoint::LOCAL);
        assert!(local.remote_by_id(id).is_none());

        let registry = DeviceRegistry::new();
        let earlier = registry.insert(context("earlier", Some(other)));
        registry.insert(context("legacy", None));
        assert!(!registry.primary().is_remote());
        registry
            .select_primary(context("primary", Some(id)))
            .unwrap();
        assert!(registry.select_primary(context("second", None)).is_err());
        // A name already connected beside the primary keeps its entry.
        assert_eq!(registry.insert(context("earlier", None)), earlier);
        assert!(registry.primary().is_remote());
        assert_eq!(registry.primary().profile().unwrap().name, "primary");
        assert_eq!(registry.remote_by_id(id), Some(registry.primary()));
        assert_eq!(registry.remote_by_id(other), Some(earlier));
        assert_eq!(registry.remote_by_name("earlier"), Some(earlier));
        assert_eq!(registry.primary().device_id(), Some(id));
        assert_eq!(registry.remote_by_name("legacy").unwrap().device_id(), None);
    }

    #[test]
    fn a_bridge_directory_belongs_only_to_the_entry_that_created_it() {
        let registry = DeviceRegistry::new();
        let first = registry.insert(ConnectionContext::new(Device {
            name: "first".into(),
            host: "first".into(),
            executable: "cagents".into(),
        }));
        let second = registry.insert(ConnectionContext::new(Device {
            name: "second".into(),
            host: "second".into(),
            executable: "cagents".into(),
        }));
        let root = tempfile::tempdir().unwrap();
        let runtime = || Ok(root.path().to_owned());
        let a = first.0.unwrap().socket_path_in(true, runtime).unwrap();
        let b = second.0.unwrap().socket_path_in(true, runtime).unwrap();
        assert!(is_bridge_socket(&a) && is_bridge_socket(&b));
        let owner = |socket: &Path| registry.owner_of(bridge_directory(socket).unwrap());
        assert!(std::ptr::eq(owner(&a).unwrap(), first.0.unwrap()));
        assert!(std::ptr::eq(owner(&b).unwrap(), second.0.unwrap()));
        // A retired bridge keeps its owner for a reply already in flight.
        first.0.unwrap().close();
        assert!(std::ptr::eq(owner(&a).unwrap(), first.0.unwrap()));
        assert!(owner(&root.path().join("device-0123456789ab/daemon.sock")).is_none());
        assert!(!is_bridge_socket(&root.path().join("cagentsd.sock")));
        second.0.unwrap().close();
    }

    /// A request's socket names its daemon: the primary's selected socket
    /// counts toward the primary alone, a connected device's bridge toward
    /// that device, and the primary's other bridge, or a bridge no entry
    /// created, toward nothing, so one device's outage never shows as
    /// another's.
    #[cfg(feature = "ui")]
    #[test]
    fn a_socket_counts_only_toward_its_own_device() {
        use crate::daemon_health::{Target, socket_target_beside};
        let laptop: DeviceId = "b6fee368-3b3e-415a-b33b-5c271ed98ba6".parse().unwrap();
        let studio: DeviceId = "6affbec6-604a-4dab-a8fe-ec78ba8ab341".parse().unwrap();
        let context = |name: &str, id| {
            ConnectionContext::with_binding(
                Device {
                    name: name.into(),
                    host: name.into(),
                    executable: "cagents".into(),
                },
                Some(identity::Binding::new(PathBuf::new(), Some(id))),
            )
        };
        let root = tempfile::tempdir().unwrap();
        let runtime = || Ok(root.path().to_owned());
        let local = root.path().join("cagentsd.sock");
        let here = || Some(local.clone());

        // A saved device is the primary, and another is connected beside it.
        let registry = DeviceRegistry::new();
        registry.select_primary(context("laptop", laptop)).unwrap();
        let other = registry.insert(context("studio", studio));
        let primary = registry.primary().0.unwrap();
        let selected = primary.socket_path_in(false, runtime).unwrap();
        let unstarted = primary.socket_path_in(true, runtime).unwrap();
        let bridge = other.0.unwrap().socket_path_in(true, runtime).unwrap();
        let target = |socket: &Path| socket_target_beside(&registry, socket, here);
        assert_eq!(
            registry.endpoint_of_socket_beside(&bridge, here),
            Some(other)
        );
        assert_eq!(
            target(&bridge),
            Some(Target::Device(DeviceKey::Device(studio)))
        );
        // The primary's own bridges are the primary's, whose banner counts
        // only its selected socket.
        assert_eq!(
            registry.endpoint_of_socket_beside(&selected, here),
            Some(registry.primary())
        );
        assert_eq!(target(&unstarted), None);
        assert_eq!(target(&selected), None);
        // This computer's daemon is reached directly, never as the primary.
        assert_eq!(
            registry.endpoint_of_socket_beside(&local, here),
            Some(DeviceEndpoint::LOCAL)
        );
        assert_ne!(target(&local), Some(Target::Primary));
        assert_eq!(
            target(&local),
            DeviceEndpoint::LOCAL
                .device_id()
                .map(|id| Target::Device(DeviceKey::Device(id)))
        );
        // A bridge no entry created, or another socket, is no one's.
        let stray = root.path().join("device-0123456789ab/daemon.sock");
        assert_eq!(registry.endpoint_of_socket_beside(&stray, here), None);
        assert_eq!(target(&stray), None);
        assert_eq!(target(&root.path().join("elsewhere.sock")), None);

        // With this computer as the primary, its socket is the primary's
        // selected one, which `socket_target` names before asking here, so
        // it counts toward no other device.
        let registry = DeviceRegistry::new();
        assert_eq!(socket_target_beside(&registry, &local, here), None);
        primary.close();
        other.0.unwrap().close();
    }

    /// What SSH said when the newest stream failed on its own.
    fn newest_unreachable(transport: &Transport) -> Option<String> {
        transport
            .newest_stream()
            .and_then(|status| status.failure().unreachable)
            .map(|reason| reason.to_string())
    }

    fn newest_silence(transport: &Transport) -> Option<Silence> {
        let status = transport.newest_stream()?;
        silence(&status, &status.failure())
    }

    fn start_fixture(
        child: std::process::Child,
        stream: UnixStream,
        transport: Option<Arc<Transport>>,
    ) -> io::Result<Forwarding> {
        let status = transport.as_ref().map_or_else(
            || Arc::new(StreamStatus::new(None, false, CarrierDiagnostics::Ssh)),
            |transport| transport.begin_stream(None, false, CarrierDiagnostics::Ssh),
        );
        Forwarding::start(child, stream, transport, status)
    }

    fn fixture_transport(device: Device, directory: PathBuf) -> Arc<Transport> {
        Arc::new(Transport {
            device,
            carrier: Arc::new(SshCarrier),
            no_start: false,
            directory,
            pool: Arc::new(Mutex::new(Vec::new())),
            paused: Mutex::new(None),
            accept_error: Mutex::new(None),
            stream: Mutex::new(None),
            cancelled: Cancellation::new().unwrap(),
        })
    }

    #[test]
    fn releasing_an_old_slot_only_changes_its_originating_pool() {
        let old = Arc::new(Mutex::new(Vec::new()));
        let new = Arc::new(Mutex::new(Vec::new()));
        let (old_slot, _) = Slot::acquire(&old);
        let (new_slot, _) = Slot::acquire(&new);
        drop(old_slot);
        assert_eq!(old.lock().unwrap()[0].streams, 0);
        assert_eq!(new.lock().unwrap()[0].streams, 1);
        drop(new_slot);
        assert_eq!(new.lock().unwrap()[0].streams, 0);
    }

    #[test]
    fn cancellation_interrupts_startup_coordination_without_unlocking_the_owner() {
        let lock = Arc::new(Mutex::new(()));
        let held = lock.lock().unwrap();
        let cancelled = Arc::new(Cancellation::new().unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        let worker_lock = lock.clone();
        let worker_cancelled = cancelled.clone();
        let worker = thread::spawn(move || {
            tx.send(lock_starting(&worker_lock, &worker_cancelled).is_err())
                .unwrap();
        });
        cancelled.cancel();
        assert!(rx.recv_timeout(Duration::from_secs(1)).unwrap());
        assert!(lock.try_lock().is_err());
        drop(held);
        worker.join().unwrap();
    }

    #[test]
    fn bridge_close_releases_listener_without_reopening_a_closed_context() {
        let context = ConnectionContext::new(Device {
            name: "fixture".into(),
            host: "unused-fixture".into(),
            executable: "cagents".into(),
        });
        // No remote connection is made: exercise the real listener/cancellation
        // ownership with a private local socket and the production accept loop.
        let directory = tempfile::tempdir().unwrap();
        let transport = fixture_transport(context.device.clone(), directory.path().to_path_buf());
        let path = directory.path().join("daemon.sock");
        let listener = crate::descriptor::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let owned = transport.clone();
        let worker = thread::spawn(move || run_bridge(listener, owned));
        context.bridges.lock().unwrap()[0] = Some(Bridge {
            transport,
            worker: Some(worker),
        });
        assert_eq!(context.socket_path().unwrap(), path);
        let started = Instant::now();
        context.close();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(!path.exists());
        assert!(context.socket_path().is_err());
    }

    /// A device window holds one SSH stream per card and chat, each costing
    /// the window about ten descriptors. At the customary soft limit the
    /// bridge ran out at about ninety and dropped each new connection with
    /// its request unread, which the client read as `ECONNRESET`: a project
    /// row then said "Connection reset by peer (os error 104)".
    #[test]
    fn a_device_window_holds_more_streams_than_the_customary_descriptor_limit_allows() {
        use std::io::{Read, Write};
        const CHILD: &str = "CAGENTS_TEST_DEVICE_DESCRIPTOR_LIMIT";
        const TEST: &str = "device::tests::a_device_window_holds_more_streams_than_the_customary_descriptor_limit_allows";
        // A tenth of the customary limit, so a tenth of the streams exceed it.
        const SOFT_LIMIT: libc::rlim_t = 102;
        const STREAMS: usize = 24;
        if std::env::var_os(CHILD).is_none() {
            let root = tempfile::tempdir().unwrap();
            let bin = root.path().join("bin");
            let runtime = root.path().join("runtime");
            fs::create_dir(&bin).unwrap();
            fs::create_dir(&runtime).unwrap();
            fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
            // The device echoes; what is measured is this computer's side.
            // It predates multiplexing, so each connection is its own stream,
            // as with a device running an older cagents.
            let ssh = bin.join("ssh");
            fs::write(
                &ssh,
                b"#!/bin/sh\ncase \"$*\" in *--multiplex*)\n  echo \"error: unexpected argument '--multiplex' found\" >&2\n  exit 2;;\nesac\nexec cat\n",
            )
            .unwrap();
            fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700)).unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env(CHILD, "1")
                .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                .env("XDG_CONFIG_HOME", root.path().join("config"))
                .env("XDG_DATA_HOME", root.path().join("data"))
                .env("XDG_RUNTIME_DIR", &runtime)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "isolated descriptor-limit test failed: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        }
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: both calls only read or write this live rlimit, in a
        // process of this test's own.
        unsafe {
            assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit), 0);
            assert!(limit.rlim_max > SOFT_LIMIT * 4, "the fixture needs room");
            limit.rlim_cur = SOFT_LIMIT;
            assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &limit), 0);
        }
        save(Device {
            name: "fixture".into(),
            host: "fixture".into(),
            executable: "cagents".into(),
        })
        .unwrap();
        select(Some("fixture")).unwrap();
        let socket = socket_path().unwrap().unwrap();
        let mut streams = Vec::new();
        for index in 0..STREAMS {
            let mut stream =
                crate::control::connect_control_socket(&socket, Duration::from_secs(5)).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let request = format!("request {index:02}\n");
            stream.write_all(request.as_bytes()).unwrap();
            let mut reply = vec![0; request.len()];
            stream
                .read_exact(&mut reply)
                .unwrap_or_else(|error| panic!("stream {index} lost its request: {error}"));
            assert_eq!(reply, request.as_bytes());
            // Held, as a card's connection is.
            streams.push(stream);
        }
        let mut raised = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: reads into this live rlimit.
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut raised) },
            0
        );
        assert!(raised.rlim_cur > SOFT_LIMIT, "{}", raised.rlim_cur);
        drop(streams);
        drop(Cleanup);
    }

    fn emfile() -> io::Error {
        io::Error::from_raw_os_error(libc::EMFILE)
    }

    #[test]
    fn a_bridge_keeps_accepting_after_running_out_of_descriptors() {
        let directory = tempfile::tempdir().unwrap();
        let transport = fixture_transport(
            Device {
                name: "fixture".into(),
                host: "must-not-connect".into(),
                executable: "cagents".into(),
            },
            directory.path().to_path_buf(),
        );
        let path = directory.path().join("daemon.sock");
        let listener = crate::descriptor::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let (accepted_tx, accepted_rx) = std::sync::mpsc::channel();
        let mut failures = 3;
        let owned = transport.clone();
        let worker = thread::spawn(move || {
            run_bridge_with(listener, owned, move |listener| {
                if failures > 0 {
                    failures -= 1;
                    return Err(emfile());
                }
                // Counted rather than forwarded, so no SSH starts; the loop
                // goes straight back to accepting.
                let (stream, _) = crate::descriptor::accept(listener)?;
                drop(stream);
                accepted_tx.send(()).unwrap();
                Err(io::ErrorKind::Interrupted.into())
            })
        });
        let _client = UnixStream::connect(&path).unwrap();
        accepted_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(!worker.is_finished());
        assert!(!transport.cancelled.is_cancelled());
        let error = transport.accept_error.lock().unwrap().clone().unwrap();
        assert!(error.contains(&emfile().to_string()), "{error}");
        transport.cancelled.cancel();
        worker.join().unwrap();
    }

    #[test]
    fn a_stopped_bridge_is_rebuilt_rather_than_reused() {
        const CHILD: &str = "CAGENTS_TEST_STOPPED_BRIDGE_REBUILT";
        if std::env::var_os(CHILD).is_some() {
            let root = tempfile::tempdir().unwrap();
            let context = ConnectionContext::new(Device {
                name: "fixture".into(),
                host: "must-not-connect".into(),
                executable: "cagents".into(),
            });
            let transport = fixture_transport(context.device.clone(), root.path().to_path_buf());
            let stopped = root.path().join("daemon.sock");
            let listener = crate::descriptor::bind(&stopped).unwrap();
            listener.set_nonblocking(true).unwrap();
            let owned = transport.clone();
            let worker = thread::spawn(move || {
                run_bridge_with(listener, owned, |_| {
                    Err(io::Error::from_raw_os_error(libc::EBADF))
                })
            });
            // Accepting is tried once a connection waits.
            let _waiting = UnixStream::connect(&stopped).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !worker.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            assert!(transport.cancelled.is_cancelled());
            assert!(transport.accept_error.lock().unwrap().is_some());
            context.bridges.lock().unwrap()[0] = Some(Bridge {
                transport,
                worker: Some(worker),
            });

            let rebuilt = context.socket_path_with_policy(false).unwrap();
            assert_ne!(rebuilt, stopped);
            // Something listens there now; a connection is no longer refused.
            UnixStream::connect(&rebuilt).unwrap();
            assert_eq!(context.socket_path_with_policy(false).unwrap(), rebuilt);
            context.close();
            return;
        }
        let root = tempfile::tempdir().unwrap();
        for leaf in ["home", "runtime", "config", "data", "cache", "bin"] {
            let path = root.path().join(leaf);
            fs::create_dir(&path).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        // The rebuilt bridge forwards the test's connection; this SSH fails it.
        let ssh = root.path().join("bin/ssh");
        fs::write(&ssh, b"#!/bin/sh\nexit 1\n").unwrap();
        fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700)).unwrap();
        let name = std::thread::current().name().unwrap().to_owned();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name, "--nocapture"])
            .env_clear()
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", root.path().join("bin").display()),
            )
            .env("HOME", root.path().join("home"))
            .env("XDG_RUNTIME_DIR", root.path().join("runtime"))
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("XDG_DATA_HOME", root.path().join("data"))
            .env("XDG_CACHE_HOME", root.path().join("cache"))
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
    fn delayed_bridge_worker_keeps_the_original_no_start_policy_after_cleanup() {
        let directory = tempfile::tempdir().unwrap();
        let mut transport = fixture_transport(
            Device {
                name: "fixture".into(),
                host: "fixture-host".into(),
                executable: "/fixture/cagents".into(),
            },
            directory.path().to_path_buf(),
        );
        Arc::get_mut(&mut transport).unwrap().no_start = true;
        let owned = transport.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let worker = thread::spawn(move || {
            ready_tx.send(()).unwrap();
            release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            bridge_command(&owned, None)
                .get_args()
                .map(|argument| argument.to_os_string())
                .collect::<Vec<_>>()
        });
        let ready = ready_rx.recv_timeout(Duration::from_secs(5));
        transport.cancelled.cancel();
        drop(transport);
        let _ = release_tx.send(());
        let command = worker.join().unwrap();
        ready.unwrap();
        assert_eq!(
            command.last().unwrap(),
            "'/fixture/cagents' --no-start daemon bridge"
        );
    }

    #[test]
    fn recovery_readers_and_explicit_actions_keep_separate_bridge_policies() {
        let root = tempfile::tempdir().unwrap();
        let context = ConnectionContext::new(Device {
            name: "fixture".into(),
            host: "must-not-connect".into(),
            executable: "/fixture/cagents".into(),
        });
        let mut retained = Vec::new();
        for no_start in [false, true] {
            let directory = root.path().join(if no_start { "reader" } else { "action" });
            fs::create_dir(&directory).unwrap();
            let mut transport = fixture_transport(context.device.clone(), directory.clone());
            Arc::get_mut(&mut transport).unwrap().no_start = no_start;
            retained.push(transport.clone());
            context.bridges.lock().unwrap()[usize::from(no_start)] = Some(Bridge {
                transport,
                worker: None,
            });
        }
        let reader = context.socket_path_with_policy(true).unwrap();
        let action = context.socket_path_with_policy(false).unwrap();
        assert_ne!(reader, action);
        assert_eq!(context.socket_path_with_policy(true).unwrap(), reader);
        assert_eq!(context.socket_path_with_policy(false).unwrap(), action);
        let command = |transport: &Transport| {
            bridge_command(transport, None)
                .get_args()
                .last()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        };
        assert_eq!(command(&retained[0]), "'/fixture/cagents' daemon bridge");
        assert_eq!(
            command(&retained[1]),
            "'/fixture/cagents' --no-start daemon bridge"
        );
        context.close();
        assert!(
            retained
                .iter()
                .all(|transport| transport.cancelled.is_cancelled())
        );
        assert!(context.socket_path_with_policy(true).is_err());
        assert!(context.socket_path_with_policy(false).is_err());
    }

    #[test]
    fn finishing_initial_restore_returns_default_remote_connections_to_the_ordinary_bridge() {
        const CHILD: &str = "CAGENTS_TEST_REMOTE_RESTORE_FINISHED";
        if std::env::var_os(CHILD).is_some() {
            crate::instance::initialize_window_restore_policy(
                crate::instance::WindowRestorePolicy::ExistingOnly,
            )
            .unwrap();
            let root = tempfile::tempdir().unwrap();
            let context = ConnectionContext::new(Device {
                name: "fixture".into(),
                host: "must-not-connect".into(),
                executable: "/fixture/cagents".into(),
            });
            let mut captured = Vec::new();
            for no_start in [false, true] {
                let directory = root
                    .path()
                    .join(if no_start { "reader" } else { "ordinary" });
                fs::create_dir(&directory).unwrap();
                let mut transport = fixture_transport(context.device.clone(), directory);
                Arc::get_mut(&mut transport).unwrap().no_start = no_start;
                captured.push(transport.clone());
                context.bridges.lock().unwrap()[usize::from(no_start)] = Some(Bridge {
                    transport,
                    worker: None,
                });
            }
            let initial = context.socket_path().unwrap();
            assert_eq!(initial, captured[1].directory.join("daemon.sock"));
            crate::instance::finish_window_restore();
            assert_eq!(
                context.socket_path().unwrap(),
                captured[0].directory.join("daemon.sock")
            );
            assert_eq!(context.socket_path_with_policy(true).unwrap(), initial);
            let command = bridge_command(&captured[1], None);
            assert_eq!(
                command.get_args().last().unwrap(),
                "'/fixture/cagents' --no-start daemon bridge"
            );
            let command = bridge_command(&captured[0], None);
            assert_eq!(
                command.get_args().last().unwrap(),
                "'/fixture/cagents' daemon bridge"
            );
            context.close();
            return;
        }
        let root = tempfile::tempdir().unwrap();
        for leaf in ["home", "runtime", "config", "data", "cache"] {
            fs::create_dir(root.path().join(leaf)).unwrap();
        }
        let name = std::thread::current().name().unwrap().to_owned();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", &name, "--nocapture"])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", root.path().join("home"))
            .env("XDG_RUNTIME_DIR", root.path().join("runtime"))
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("XDG_DATA_HOME", root.path().join("data"))
            .env("XDG_CACHE_HOME", root.path().join("cache"))
            .env(CHILD, "1");
        if let Some(authority) = std::env::var_os(crate::agent_execution::AUTHORITY_ENV) {
            command.env(crate::agent_execution::AUTHORITY_ENV, authority);
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn remote_absence_is_published_before_eof_and_requires_both_typed_receipts() {
        use std::io::Read;
        let resolve = "ssh: Could not resolve hostname fixture: Name or service not known";
        for (code, diagnostic, missing, delayed, unreachable) in [
            (69, BRIDGE_ABSENT_MARKER, true, false, None),
            (255, BRIDGE_ABSENT_MARKER, false, false, None),
            (69, "ordinary SSH failure", false, false, None),
            (69, BRIDGE_ABSENT_MARKER, true, true, None),
            (
                69,
                "cagents daemon bridge: started\ncagents daemon bridge: daemon_not_running",
                true,
                false,
                None,
            ),
            // SSH's own failure names what stopped it.
            (
                255,
                resolve,
                false,
                false,
                Some("Could not resolve hostname fixture: Name or service not known"),
            ),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let transport = fixture_transport(
                Device {
                    name: "fixture".into(),
                    host: "unused-fixture".into(),
                    executable: "cagents".into(),
                },
                directory.path().to_path_buf(),
            );
            let script = if delayed {
                "exec 1>&-; printf '%s\n' \"$3\" >&2; sleep .05; printf '%s\n' \"$1\" >&2; exit \"$2\""
            } else {
                "printf '%s\n' \"$1\" >&2; exit \"$2\""
            };
            let child = Command::new("/bin/sh")
                .arg("-c")
                .arg(script)
                .arg("fixture")
                .arg(diagnostic)
                .arg(code.to_string())
                .arg("banner".repeat(1000))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let (mut client, server) = UnixStream::pair().unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let forwarding = start_fixture(child, server, Some(transport.clone())).unwrap();
            let device = transport.device.clone();
            let worker = thread::spawn(move || forwarding.finish(&device));
            let mut output = Vec::new();
            let read = client.read_to_end(&mut output);
            let observed = transport.newest_stream().unwrap().failure().daemon_missing;
            let settled = worker.join();
            read.unwrap();
            settled.unwrap().unwrap();
            assert_eq!(
                observed, missing,
                "EOF must observe the settled remote receipt"
            );
            assert_eq!(
                newest_unreachable(&transport).as_deref(),
                unreachable,
                "{diagnostic}"
            );
        }
    }

    #[test]
    fn stderr_written_between_an_empty_read_and_cancellation_is_kept() {
        use std::io::{Read, Write};

        struct LateStderr<'a> {
            reader: UnixStream,
            writer: UnixStream,
            stop: &'a Cancellation,
        }

        impl Read for LateStderr<'_> {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                let result = self.reader.read(buffer);
                if result
                    .as_ref()
                    .is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock)
                    && !self.stop.is_cancelled()
                {
                    // The child writes its last diagnostic and exits before
                    // the consumer can act on the empty read.
                    self.writer
                        .write_all(b"me@fixture: Permission denied (publickey).\n")?;
                    self.stop.cancel();
                }
                result
            }
        }

        impl AsFd for LateStderr<'_> {
            fn as_fd(&self) -> BorrowedFd<'_> {
                self.reader.as_fd()
            }
        }

        let (reader, writer) = UnixStream::pair().unwrap();
        reader.set_nonblocking(true).unwrap();
        let stop = Cancellation::new().unwrap();
        let stderr = LateStderr {
            reader,
            writer,
            stop: &stop,
        };
        let status = StreamStatus::new(None, false, CarrierDiagnostics::Ssh);
        let detail = capture_diagnostics(stderr, &stop, &status);
        assert_eq!(
            ssh_reason(&detail.tail).as_deref(),
            Some("me@fixture: Permission denied (publickey)")
        );
    }

    #[test]
    fn only_a_device_that_never_answered_reads_as_unreachable() {
        use std::io::Read;
        let directory = tempfile::tempdir().unwrap();
        let transport = fixture_transport(
            Device {
                name: "fixture".into(),
                host: "unused-fixture".into(),
                executable: "cagents".into(),
            },
            directory.path().to_path_buf(),
        );
        let forward = |script: &str| {
            let child = Command::new("/bin/sh")
                .arg("-c")
                .arg(script)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let (mut client, server) = UnixStream::pair().unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let forwarding = start_fixture(child, server, Some(transport.clone())).unwrap();
            let device = transport.device.clone();
            let worker = thread::spawn(move || forwarding.finish(&device));
            let _ = client.read_to_end(&mut Vec::new());
            let _ = worker.join().unwrap();
            newest_unreachable(&transport)
        };
        let refused =
            "printf 'ssh: connect to host fixture port 22: Connection refused\\n' >&2; exit 255";
        assert_eq!(
            forward(refused).as_deref(),
            Some("connect to host fixture port 22: Connection refused")
        );
        // The next stream starts afresh, so an old failure is not this one's.
        assert_eq!(forward("exit 0"), None);
        // A device that answered and then dropped the connection was reached.
        assert_eq!(
            forward(
                "printf answer; printf 'Connection to fixture closed by remote host.\\n' >&2; exit 255"
            ),
            None
        );
        // SSH saying nothing is the command it ran dying, not SSH failing.
        assert_eq!(forward("exit 255"), None);
        // Nor is a command that died by a signal after its last words.
        assert_eq!(
            forward("printf 'fatal runtime error: stack overflow\\n' >&2; exit 255"),
            None
        );
        // A login banner longer than the kept diagnostics comes before
        // SSH's own error, which is still the one named.
        assert_eq!(
            forward(
                "i=0; while [ $i -lt 100 ]; do printf 'Authorized use only. Activity is logged.\\n' >&2; i=$((i+1)); done; \
                 printf 'me@fixture: Permission denied (publickey).\\n' >&2; exit 255"
            )
            .as_deref(),
            Some("me@fixture: Permission denied (publickey)")
        );
    }

    #[test]
    fn a_silent_stream_recognizes_late_and_reused_control_connections() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("control");
        let control = path.to_str();
        let first = StreamStatus::new(control, false, CarrierDiagnostics::Ssh);
        assert!(matches!(
            silence(&first, &first.failure()),
            Some(Silence::Unreachable(_))
        ));

        // SSH can publish the socket after the startup coordinator has finished.
        let listener = UnixListener::bind(&path).unwrap();
        assert_eq!(
            silence(&first, &first.failure()),
            Some(Silence::Slow(Reached::PeerReached))
        );

        let reused = StreamStatus::new(
            control,
            master_listening(path.to_str().unwrap()),
            CarrierDiagnostics::Ssh,
        );
        drop(listener);
        assert_eq!(
            silence(&reused, &reused.failure()),
            Some(Silence::Slow(Reached::PeerReached))
        );
    }

    #[test]
    fn an_older_stream_cannot_supply_a_new_streams_failure_details() {
        use std::io::Read;
        let directory = tempfile::tempdir().unwrap();
        let transport = fixture_transport(
            Device {
                name: "fixture".into(),
                host: "unused-fixture".into(),
                executable: "cagents".into(),
            },
            directory.path().to_path_buf(),
        );
        let old = transport.begin_stream(None, false, CarrierDiagnostics::Ssh);
        let child = Command::new("/bin/sh")
            .args(["-c", "printf 'older failure\n' >&2; exit 1"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (mut client, server) = UnixStream::pair().unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let forwarding =
            Forwarding::start(child, server, Some(transport.clone()), old.clone()).unwrap();
        let newer = transport.begin_stream(None, false, CarrierDiagnostics::Ssh);
        let device = transport.device.clone();
        let worker = thread::spawn(move || forwarding.finish(&device));
        client.read_to_end(&mut Vec::new()).unwrap();
        worker.join().unwrap().unwrap();
        assert!(old.failure().diagnostic.unwrap().contains("older failure"));
        let selected = transport.newest_stream().unwrap();
        assert!(Arc::ptr_eq(&newer, &selected));
        assert!(selected.failure().diagnostic.is_none());
        assert!(!selected.failure().daemon_missing);
    }

    #[test]
    fn a_device_still_silent_when_the_caller_gives_up_reads_as_unreachable() {
        let directory = tempfile::tempdir().unwrap();
        let transport = fixture_transport(
            Device {
                name: "fixture".into(),
                host: "unused-fixture".into(),
                executable: "cagents".into(),
            },
            directory.path().to_path_buf(),
        );
        let start = |script: &str| {
            let child = Command::new("/bin/sh")
                .arg("-c")
                .arg(script)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let (client, server) = UnixStream::pair().unwrap();
            (
                client,
                start_fixture(child, server, Some(transport.clone())).unwrap(),
            )
        };
        // SSH still connecting, as to a host that drops its packets.
        let (client, silent) = start("exec sleep 30");
        assert_eq!(
            newest_silence(&transport),
            Some(Silence::Unreachable(UnreachableReason::TimedOut))
        );
        // A handshake reads the diagnostic after dropping its connection.
        drop(client);
        silent.finish(&transport.device).unwrap();
        assert!(matches!(
            newest_silence(&transport),
            Some(Silence::Unreachable(_))
        ));
        // A device that has answered is reached, however slow what follows.
        let (mut client, answered) = start("printf answer; exec sleep 30");
        let mut first = [0u8; 6];
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        std::io::Read::read_exact(&mut client, &mut first).unwrap();
        assert_eq!(newest_silence(&transport), None);
        drop(answered);

        // Each stream answers for itself: an older one ending says nothing
        // about the newest, which a caller that just connected waits on.
        let (_older_client, older) = start("exec sleep 30");
        let (_newest_client, newest) = start("exec sleep 30");
        drop(older);
        assert!(matches!(
            newest_silence(&transport),
            Some(Silence::Unreachable(_))
        ));
        drop(newest);
        assert_eq!(newest_silence(&transport), None);
    }

    /// A device whose bridge said it started, then nothing more, was reached:
    /// it is slow, not unreachable, and the receipt is no part of what went
    /// wrong (#4486).
    #[test]
    fn a_device_whose_bridge_started_and_then_said_nothing_is_slow() {
        let directory = tempfile::tempdir().unwrap();
        let transport = fixture_transport(
            Device {
                name: "fixture".into(),
                host: "unused-fixture".into(),
                executable: "cagents".into(),
            },
            directory.path().to_path_buf(),
        );
        let start = |script: &str| {
            let child = Command::new("/bin/sh")
                .arg("-c")
                .arg(script)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let (client, server) = UnixStream::pair().unwrap();
            (
                client,
                start_fixture(child, server, Some(transport.clone())).unwrap(),
            )
        };
        let (client, started) = start(&format!(
            "printf 'Welcome\\n{BRIDGE_STARTED_MARKER}\\n' >&2; exec sleep 30"
        ));
        let deadline = Instant::now() + Duration::from_secs(5);
        while newest_silence(&transport) != Some(Silence::Slow(Reached::BridgeStarted)) {
            assert!(
                Instant::now() < deadline,
                "{:?}",
                newest_silence(&transport)
            );
            thread::sleep(Duration::from_millis(10));
        }
        drop(client);
        started.finish(&transport.device).unwrap();
        assert_eq!(
            newest_silence(&transport),
            Some(Silence::Slow(Reached::BridgeStarted))
        );

        // SSH failing after the bridge started is the connection dropping,
        // not the device being out of reach.
        let (mut client, dropped) = start(&format!(
            "printf '{BRIDGE_STARTED_MARKER}\\nConnection closed by 192.0.2.1 port 22\\n' >&2; exit 255"
        ));
        let device = transport.device.clone();
        let worker = thread::spawn(move || dropped.finish(&device));
        let _ = std::io::Read::read_to_end(&mut client, &mut Vec::new());
        let _ = worker.join().unwrap();
        assert_eq!(newest_unreachable(&transport), None);
        let last_error = transport
            .newest_stream()
            .unwrap()
            .failure()
            .diagnostic
            .unwrap();
        assert!(!last_error.contains(BRIDGE_STARTED_MARKER), "{last_error}");
        assert!(last_error.contains("Connection closed by"), "{last_error}");
    }

    /// prepare() reports a device SSH never reached as unreachable, one it
    /// reached that said nothing as slow, with what to try for each, and
    /// anything else as the failure it was (#4486).
    #[test]
    fn a_failed_first_request_names_how_far_it_got() {
        let device = Device {
            name: "build-host".into(),
            host: "me@build-host".into(),
            executable: "cagents".into(),
        };
        let never = failed_request_error(
            &device,
            CarrierDiagnostics::Ssh,
            Some(Silence::Unreachable(UnreachableReason::TimedOut)),
            "timed out",
            None,
        );
        assert_eq!(
            never.to_string(),
            "build-host could not be reached over SSH: it did not answer within 30 seconds. Check that `ssh me@build-host` connects without asking for a password, then try again."
        );
        assert!(unreachable(&never).is_some());
        assert!(unresponsive(&never).is_none());

        let busy = failed_request_error(
            &device,
            CarrierDiagnostics::Ssh,
            Some(Silence::Slow(Reached::BridgeStarted)),
            "timed out",
            None,
        );
        assert_eq!(busy.kind(), io::ErrorKind::TimedOut);
        assert_eq!(
            busy.to_string(),
            "build-host was reached over SSH, but its cagents daemon did not answer within 30 seconds. It may be busy or stuck: try again, or check it with `ssh me@build-host cagents daemon status`."
        );
        assert!(unreachable(&busy).is_none());
        assert_eq!(
            Reachability::from_legacy_message(&device.name, &format!("cagents: {busy}")),
            Some(Reachability::Unresponsive)
        );

        let login = failed_request_error(
            &device,
            CarrierDiagnostics::Ssh,
            Some(Silence::Slow(Reached::PeerReached)),
            "timed out",
            None,
        );
        assert_eq!(
            unresponsive(&login).map(|slow| slow.reached),
            Some(Reached::PeerReached)
        );
        assert_eq!(
            login.to_string(),
            "build-host was reached over SSH, but nothing came back from cagents there within 30 seconds. A slow login, such as a shell profile or home directory that hangs, or a stuck cagents daemon can cause this: check that `ssh me@build-host true` returns quickly and that `ssh me@build-host cagents daemon status` answers, then try again."
        );

        let other = failed_request_error(
            &device,
            CarrierDiagnostics::Ssh,
            None,
            "handshake refused",
            Some("SSH to me@build-host exited 1: no such file".into()),
        );
        assert!(unreachable(&other).is_none() && unresponsive(&other).is_none());
        assert_eq!(
            other.to_string(),
            "could not connect to device build-host (SSH host me@build-host): handshake refused; verify `ssh me@build-host cagents daemon start`; SSH to me@build-host exited 1: no such file"
        );
    }

    /// A command the messages suggest runs as written on this computer:
    /// the device's shell reads `~/`, and nothing is split here.
    #[test]
    fn a_suggested_ssh_command_reaches_the_saved_executable() {
        assert_eq!(
            ssh_command_hint("box", "/opt/cagents/bin/cagents", "daemon status"),
            "ssh box /opt/cagents/bin/cagents daemon status"
        );
        assert_eq!(
            ssh_command_hint("box", "~/.local/bin/cagents", "daemon status"),
            "ssh box '~/.local/bin/cagents daemon status'"
        );
        assert_eq!(
            ssh_command_hint("box", "~/my tools/cagents", "daemon start"),
            r#"ssh box '"$HOME"/'\''my tools/cagents'\'' daemon start'"#
        );
        let slow = Unresponsive {
            device: "box".into(),
            recovery: Recovery::Ssh {
                host: "box".into(),
                executable: "~/cagents".into(),
            },
            reached: Reached::BridgeStarted,
            connection: None,
        };
        assert!(
            slow.to_string()
                .contains("check it with `ssh box '~/cagents daemon status'`.")
        );
    }

    #[test]
    fn a_device_ssh_cannot_reach_is_named_with_what_ssh_said() {
        assert_eq!(
            ssh_reason(
                "** WARNING: connection is not using a post-quantum key exchange algorithm.\n\
                 ssh: connect to host build-host port 22: Connection timed out\n"
            )
            .as_deref(),
            Some("connect to host build-host port 22: Connection timed out")
        );
        assert_eq!(
            ssh_reason("user@build-host: Permission denied (publickey).").as_deref(),
            Some("user@build-host: Permission denied (publickey)")
        );
        // A command that died on the device leaves SSH nothing to say.
        assert_eq!(ssh_reason("\n"), None);
        let error = failed_request_error(
            &Device {
                name: "build-host".into(),
                host: "me@build-host".into(),
                executable: "cagents".into(),
            },
            CarrierDiagnostics::Ssh,
            Some(Silence::Unreachable(UnreachableReason::Reported(
                "connect to host build-host port 22: Connection timed out".into(),
            ))),
            "connection closed",
            None,
        );
        let message = error.to_string();
        assert_eq!(
            message,
            "build-host could not be reached over SSH: connect to host build-host port 22: Connection timed out. Check that `ssh me@build-host` connects without asking for a password, then try again."
        );
        assert!(unreachable(&error).is_some());
        // A window passes its failure on as text, still recognizable.
        assert_eq!(
            Reachability::from_legacy_message("build-host", &format!("cagents: {message}")),
            Some(Reachability::Unreachable)
        );
        assert_eq!(
            Reachability::from_legacy_message(
                "build-host",
                "build-host runs an older cagents (protocol 208) than this computer (protocol 210)."
            ),
            None
        );
    }

    #[test]
    fn closing_transport_reaps_only_its_owned_forwarding_child() {
        let directory = tempfile::tempdir().unwrap();
        let transport = fixture_transport(
            Device {
                name: "fixture".into(),
                host: "unused-fixture".into(),
                executable: "cagents".into(),
            },
            directory.path().to_path_buf(),
        );
        let child = Command::new("/bin/sleep")
            .arg("30")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id();
        let (_client, server) = UnixStream::pair().unwrap();
        let forwarding = start_fixture(child, server, Some(transport.clone())).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let device = transport.device.clone();
        let worker = thread::spawn(move || {
            tx.send(forwarding.finish(&device)).unwrap();
        });
        assert!(matches!(
            rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));
        transport.cancelled.cancel();
        rx.recv_timeout(Duration::from_secs(2)).unwrap().unwrap();
        worker.join().unwrap();
        // SAFETY: only querying our exact fixture child; no PID discovery/signal.
        assert_eq!(
            unsafe { libc::waitpid(pid as libc::pid_t, std::ptr::null_mut(), libc::WNOHANG) },
            -1
        );
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
        assert!(
            transport
                .newest_stream()
                .unwrap()
                .failure()
                .diagnostic
                .is_none(),
            "intentional closure is not a device connection error"
        );
    }

    #[test]
    fn cancellation_wakes_a_copy_blocked_on_peer_backpressure() {
        use std::io::Write;
        let (mut reader, mut input) = UnixStream::pair().unwrap();
        let (mut writer, _peer_not_reading) = UnixStream::pair().unwrap();
        reader.set_nonblocking(true).unwrap();
        writer.set_nonblocking(true).unwrap();
        let padding = [0u8; 65536];
        loop {
            match writer.write(&padding) {
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("fill owned socket: {error}"),
            }
        }
        input.write_all(b"pending bytes").unwrap();
        let stop = Arc::new(Cancellation::new().unwrap());
        let copy_stop = stop.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = thread::spawn(move || {
            tx.send(copy_transport(
                &mut reader,
                &mut writer,
                &copy_stop,
                None,
                None,
            ))
            .unwrap();
        });
        // The socket remains full; successful completion requires cancellation,
        // independently of whether the worker has reached poll yet.
        assert!(matches!(
            rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));
        stop.cancel();
        assert_eq!(rx.recv_timeout(Duration::from_secs(1)).unwrap().unwrap(), 0);
        worker.join().unwrap();
    }

    #[test]
    fn device_configuration_rejects_a_fifo_without_a_writer() {
        const CHILD: &str = "CAGENTS_TEST_DEVICE_CONFIG_FIFO";
        if let Some(path) = std::env::var_os(CHILD) {
            let path = PathBuf::from(path);
            let before = fs::symlink_metadata(&path).unwrap();
            assert_eq!(
                list_from_path(&path).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            use std::os::unix::fs::{FileTypeExt, MetadataExt};
            let after = fs::symlink_metadata(&path).unwrap();
            assert!(after.file_type().is_fifo());
            assert_eq!((before.dev(), before.ino()), (after.dev(), after.ino()));
            fs::write(path.with_extension("verified"), b"FIFO refused").unwrap();
            return;
        }
        use std::os::unix::ffi::OsStrExt;
        // The parent retains the fixture even if a regressed child is killed.
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("devices.json");
        let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: name is a live NUL-terminated path in the owned fixture.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        // Bound a regression in open itself without leaving a blocked test
        // thread or changing this process's environment.
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "device::tests::device_configuration_rejects_a_fifo_without_a_writer",
                "--nocapture",
            ])
            .env(CHILD, &path)
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(status.success(), "isolated FIFO reader failed: {status}");
                assert_eq!(
                    fs::read(path.with_extension("verified")).unwrap(),
                    b"FIFO refused"
                );
                break;
            }
            if Instant::now() >= deadline {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("device configuration reader waited for a FIFO writer");
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_saved_device_is_named_by_its_id_without_connecting_or_reading() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("devices.json");
        let fresh = || -> DeviceId { uuid::Uuid::new_v4().to_string().parse().unwrap() };
        let id = fresh();
        let write = |name: &str| {
            let saved = format!(r#",{{"name":"{name}","host":"b","device_id":"{id}"}}"#);
            fs::write(
                &path,
                format!(r#"{{"devices":[{{"name":"laptop","host":"a"}}{saved}]}}"#),
            )
            .unwrap();
        };
        write("studio");
        assert_eq!(saved_name(id), None, "nothing is read to answer");
        list_from_path(&path).unwrap();
        assert_eq!(saved_name(id).as_deref(), Some("studio"));
        assert_eq!(saved_name(fresh()), None);
        write("desk");
        assert_eq!(
            saved_name(id).as_deref(),
            Some("studio"),
            "until it is read again"
        );
        list_from_path(&path).unwrap();
        assert_eq!(saved_name(id).as_deref(), Some("desk"));
        fs::write(&path, r#"{"devices":[{"name":"laptop","host":"a"}]}"#).unwrap();
        list_from_path(&path).unwrap();
        assert_eq!(
            saved_name(id).as_deref(),
            Some("desk"),
            "a removed device keeps its last name"
        );
    }

    #[test]
    fn device_configuration_preserves_regular_symlink_missing_and_bounds_contracts() {
        use std::os::unix::fs::symlink;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("devices.json");
        assert!(list_from_path(&path).unwrap().is_empty());
        let document = br#"{"devices":[{"name":"fixture","host":"offline"}]}"#;
        fs::write(&path, document).unwrap();
        let loaded = list_from_path(&path).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].name, "fixture");
        assert_eq!(loaded[0].executable, "cagents");
        let link = directory.path().join("linked.json");
        symlink(&path, &link).unwrap();
        assert_eq!(list_from_path(&link).unwrap()[0].host, "offline");
        let mut exact = document.to_vec();
        exact.resize(64 * 1024, b' ');
        fs::write(&path, &exact).unwrap();
        assert_eq!(list_from_path(&link).unwrap().len(), 1);
        exact.push(b' ');
        fs::write(&path, &exact).unwrap();
        assert!(
            list_from_path(&path)
                .unwrap_err()
                .to_string()
                .contains("64 KiB")
        );
        fs::write(&path, br#"{"devices":[{"name":"fixture","host":"offline"},{"name":"fixture","host":"offline"}]}"#).unwrap();
        assert!(
            list_from_path(&path)
                .unwrap_err()
                .to_string()
                .contains("duplicate")
        );
        fs::write(&path, br#"{"devices":[{"name":"local","host":"offline"}]}"#).unwrap();
        assert!(list_from_path(&path).is_err());
        assert_eq!(
            list_from_path(directory.path()).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
    fn profile(name: &str, host: &str, executable: &str) -> Device {
        Device {
            name: name.into(),
            host: host.into(),
            executable: executable.into(),
        }
    }

    #[test]
    fn device_configuration_accepts_extensions_and_keeps_the_existing_carrier() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("devices.json");
        fs::write(
            &path,
            br#"{
                "future_registry_field": ["ignored"],
                "devices": [{
                    "name": "build",
                    "host": "fw16",
                    "carrier": {"kind":"ssh","host":"future-host","future_carrier_field":true},
                    "future_device_field": {"nested": 1}
                }]
            }"#,
        )
        .unwrap();
        let build = profile("build", "fw16", "cagents");
        assert_eq!(list_from_path(&path).unwrap(), [build.clone()]);

        let before = fs::read(&path).unwrap();
        save_to_path(&path, build.clone()).unwrap();
        assert_eq!(fs::read(&path).unwrap(), before);

        let other = profile("other", "other-host", "cagents");
        save_to_path(&path, other.clone()).unwrap();
        assert_eq!(list_from_path(&path).unwrap(), [build, other]);
        let saved = read_devices(&path).unwrap();
        assert_eq!(
            saved[0].carrier.as_deref().unwrap().get(),
            r#"{"kind":"ssh","host":"future-host","future_carrier_field":true}"#
        );
        assert!(saved[1].carrier.is_none());
    }

    #[test]
    fn device_save_writes_the_legacy_registry_bytes() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("devices.json");
        let build = profile("build", "fw16", "cagents");
        for legacy in [
            r#"{"devices":[{"name":"build","host":"fw16"}]}"#,
            r#"{"devices":[["build","fw16"]]}"#,
            r#"{"devices":[["build","fw16","cagents"]]}"#,
        ] {
            fs::write(&path, legacy).unwrap();
            assert_eq!(list_from_path(&path).unwrap(), [build.clone()]);
            assert!(read_devices(&path).unwrap()[0].carrier.is_none());
            save_to_path(&path, build.clone()).unwrap();
            assert_eq!(fs::read(&path).unwrap(), legacy.as_bytes());
        }

        save_to_path(&path, profile("backup", "other", "~/.local/bin/cagents")).unwrap();
        assert_eq!(
            fs::read(&path).unwrap(),
            br#"{
  "devices": [
    {
      "name": "backup",
      "host": "other",
      "executable": "~/.local/bin/cagents"
    },
    {
      "name": "build",
      "host": "fw16",
      "executable": "cagents"
    }
  ]
}
"#
        );
    }

    #[test]
    fn device_save_never_writes_a_registry_its_reader_refuses() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("devices.json");
        for index in 0..MAX_DEVICES {
            save_to_path(&path, profile(&format!("d{index}"), "host", "cagents")).unwrap();
        }
        let error = save_to_path(&path, profile("extra", "host", "cagents")).unwrap_err();
        assert!(error.to_string().contains("64 devices"), "{error}");
        assert_eq!(list_from_path(&path).unwrap().len(), MAX_DEVICES);

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("devices.json");
        save_to_path(&path, profile("kept", "host", "cagents")).unwrap();
        let long = format!("/{}", "x".repeat(MAX_CONFIGURATION_BYTES));
        let error = save_to_path(&path, profile("long", "host", &long)).unwrap_err();
        assert!(error.to_string().contains("64 KiB"), "{error}");
        assert_eq!(
            list_from_path(&path).unwrap(),
            [profile("kept", "host", "cagents")]
        );
    }

    #[test]
    fn device_save_refuses_to_repoint_a_name_and_accepts_the_same_profile() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("devices.json");
        save_to_path(&path, profile("build", "fw16", "cagents")).unwrap();
        save_to_path(&path, profile("build", "fw16", "cagents")).unwrap();
        let error = save_to_path(&path, profile("build", "other", "cagents")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(
            list_from_path(&path).unwrap(),
            [profile("build", "fw16", "cagents")]
        );
    }

    #[test]
    fn concurrent_device_saves_keep_every_profile() {
        const WINDOWS: usize = 16;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("devices.json");
        let start = Arc::new(std::sync::Barrier::new(WINDOWS));
        let saves = (0..WINDOWS)
            .map(|index| {
                let path = path.clone();
                let start = start.clone();
                thread::spawn(move || {
                    start.wait();
                    save_to_path(&path, profile(&format!("w{index}"), "host", "cagents"))
                })
            })
            .collect::<Vec<_>>();
        for save in saves {
            save.join().unwrap().unwrap();
        }
        assert_eq!(list_from_path(&path).unwrap().len(), WINDOWS);
    }

    #[test]
    fn bridge_runtime_fallback_requires_owned_private_real_directory() {
        use std::os::unix::fs::symlink;
        let base = tempfile::tempdir().unwrap();
        let uid = unsafe { libc::geteuid() };
        let directory = base.path().join(uid.to_string());
        assert!(bridge_runtime_directory(base.path(), uid).is_err());
        fs::create_dir(&directory).unwrap();
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            bridge_runtime_directory(base.path(), uid).unwrap(),
            directory
        );
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(bridge_runtime_directory(base.path(), uid).is_err());
        fs::remove_dir(&directory).unwrap();
        symlink(base.path(), &directory).unwrap();
        assert!(bridge_runtime_directory(base.path(), uid).is_err());
        fs::remove_file(&directory).unwrap();
        fs::write(&directory, b"not a directory").unwrap();
        assert!(bridge_runtime_directory(base.path(), uid).is_err());
    }

    #[test]
    fn binary_bridge_flushes_a_response_before_reading_the_next_frame() {
        struct Writer {
            pending: Vec<u8>,
            visible: std::sync::Arc<Mutex<Vec<u8>>>,
        }
        impl io::Write for Writer {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.pending.extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                self.visible.lock().unwrap().extend(self.pending.drain(..));
                Ok(())
            }
        }
        struct Reader {
            visible: std::sync::Arc<Mutex<Vec<u8>>>,
            sent: bool,
        }
        impl io::Read for Reader {
            fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
                if self.sent {
                    assert_eq!(*self.visible.lock().unwrap(), b"binary-response");
                    return Ok(0);
                }
                self.sent = true;
                bytes[..15].copy_from_slice(b"binary-response");
                Ok(15)
            }
        }
        let visible = std::sync::Arc::new(Mutex::new(Vec::new()));
        let mut reader = Reader {
            visible: visible.clone(),
            sent: false,
        };
        let mut writer = Writer {
            visible,
            pending: Vec::new(),
        };
        assert_eq!(
            copy_flushed(&mut reader, &mut writer, |_| Ok(())).unwrap(),
            15
        );
    }
    #[test]
    fn device_windows_are_separate_and_bounded() {
        assert_ne!(
            scoped_window_slot("a-b", "c"),
            scoped_window_slot("a", "b-c")
        );
        assert_ne!(
            scoped_window_slot("build-host", "primary"),
            "build-host-primary"
        );
        assert_eq!(
            scoped_window_slot("build-host", "primary"),
            scoped_window_slot("build-host", "primary")
        );
        crate::instance::validate_window_slot(&scoped_window_slot(
            "long-device-name",
            "a-very-long-but-valid-window-name",
        ))
        .unwrap();
    }
    #[test]
    fn fresh_device_slots_fit_legacy_exact_reopen_without_aliasing_named_slots() {
        let fresh = fresh_window_slot();
        let named = scoped_window_slot("build-host", "primary");
        assert!(is_fresh_window_slot(&fresh));
        assert!(!is_fresh_window_slot(&named));
        assert!(!is_fresh_window_slot("device-w00000000000000*"));
        assert_eq!(fresh.len(), named.len());
        crate::instance::validate_window_slot(&fresh).unwrap();
        let args = [
            "--device",
            "build-host",
            "--device-window-scoped",
            "--window",
            &fresh,
        ]
        .map(str::to_owned);
        let exact = crate::instance::ui_options::parse(&args).unwrap().unwrap();
        assert_eq!(exact.slot, Some(fresh.as_str()));
        assert!(exact.device_window_scoped);
        assert!(!exact.new_window);
    }

    #[test]
    fn ssh_bridge_forwards_before_an_unpublished_master_and_propagates_eof() {
        use std::io::{BufRead, Write};
        const CHILD: &str = "CAGENTS_TEST_UNPUBLISHED_SSH_MASTER";
        let Some(directory) = std::env::var_os(CHILD) else {
            let directory = tempfile::tempdir().unwrap();
            let bin = directory.path().join("bin");
            fs::create_dir(&bin).unwrap();
            let ssh = bin.join("ssh");
            fs::write(&ssh, b"#!/bin/sh\nIFS= read -r request || exit 1\nprintf 'reply:%s\\n' \"$request\"\ncat >/dev/null\n").unwrap();
            fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700)).unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "device::tests::ssh_bridge_forwards_before_an_unpublished_master_and_propagates_eof", "--nocapture"])
                .env(CHILD, directory.path())
                .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                .output().unwrap();
            assert!(
                output.status.success(),
                "isolated SSH bridge test failed: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        };
        let directory = PathBuf::from(directory);
        // A final-name collision is the real OpenSSH graceful fallback:
        // `ControlSocket ... already exists, disabling multiplexing`.
        fs::create_dir(directory.join("ssh-0")).unwrap();
        let mut connections = Vec::new();
        for _ in 0..2 {
            let (mut client, server) = UnixStream::pair().unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            let directory = directory.clone();
            let handler = thread::spawn(move || {
                let device = Device {
                    name: "fixture".into(),
                    host: "fixture".into(),
                    executable: "cagents".into(),
                };
                let transport = fixture_transport(device, directory);
                done_tx.send(forward(&transport, server)).unwrap();
            });
            client.write_all(b"handshake\n").unwrap();
            let mut reader = std::io::BufReader::new(client.try_clone().unwrap());
            let mut response = String::new();
            reader.read_line(&mut response).unwrap();
            assert_eq!(response, "reply:handshake\n");
            connections.push((client, reader, done_rx, handler));
        }
        // Keep the first separate stream alive while the second connects.
        // Healthy traffic must release startup coordination before its 20s
        // timeout, rather than serializing all later handshakes behind it.
        for (_, _, done, _) in &connections {
            assert!(matches!(
                done.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ));
        }
        for (client, mut reader, done, handler) in connections {
            client.shutdown(std::net::Shutdown::Write).unwrap();
            done.recv_timeout(Duration::from_secs(2)).unwrap().unwrap();
            assert_eq!(reader.read_line(&mut String::new()).unwrap(), 0);
            handler.join().unwrap();
        }
    }

    #[test]
    fn ssh_forwarding_ends_an_idle_session_when_the_caller_drops_after_write_eof() {
        use std::io::{BufRead, Write};
        use std::net::Shutdown;

        let child = Command::new("/bin/sh")
            .args([
                "-c",
                "IFS= read -r request || exit 1; IFS= read -r extra && exit 2; \
                 printf 'queued:%s\\n' \"$request\"; exec /bin/sleep 30",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (mut client, server) = UnixStream::pair().unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let transport = fixture_transport(
            Device {
                name: "fixture".into(),
                host: "fixture".into(),
                executable: "cagents".into(),
            },
            directory.path().to_owned(),
        );
        let forwarding = start_fixture(child, server, Some(transport.clone())).unwrap();
        let status = forwarding.status.clone();
        let (done, settled) = std::sync::mpsc::channel();
        let device = transport.device.clone();
        let worker = thread::spawn(move || {
            let _ = done.send(forwarding.finish(&device));
        });

        client.write_all(b"operation\n").unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        let mut request = String::new();
        std::io::BufReader::new(&client)
            .read_line(&mut request)
            .unwrap();
        assert_eq!(request, "queued:operation\n");

        drop(client);
        let result = settled.recv_timeout(Duration::from_secs(2));
        transport.cancelled.cancel();
        worker.join().unwrap();
        result
            .expect("abandonment did not end the idle SSH session")
            .unwrap();
        assert!(status.failure().diagnostic.is_none());
    }

    #[test]
    fn ssh_stdio_distinguishes_write_eof_from_an_abandoned_reply_path() {
        use std::io::{Read, Write};

        for half_close in [false, true] {
            let (stdin, ssh_input) = crate::descriptor::pipe(false).unwrap();
            let (ssh_output, stdout) = crate::descriptor::pipe(false).unwrap();
            let mut ssh_input = Some(fs::File::from(ssh_input));
            let mut ssh_output = fs::File::from(ssh_output);
            let (bridge, mut daemon) = UnixStream::pair().unwrap();
            daemon
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let (done, settled) = std::sync::mpsc::channel();
            let worker = thread::spawn(move || {
                done.send(relay_stdio(
                    bridge,
                    fs::File::from(stdin),
                    &mut fs::File::from(stdout),
                ))
                .unwrap();
            });
            ssh_input.as_mut().unwrap().write_all(b"operation").unwrap();
            let mut request = [0; 9];
            daemon.read_exact(&mut request).unwrap();
            assert_eq!(&request, b"operation");

            if half_close {
                // SSH stdin EOF must reach the daemon without closing its
                // ability to reply or ending the bridge.
                drop(ssh_input.take());
                assert_eq!(daemon.read(&mut [0]).unwrap(), 0);
                daemon.write_all(b"waiting").unwrap();
                assert!(
                    crate::descriptor::wait_for_activity(
                        ssh_output.as_fd(),
                        libc::POLLIN,
                        Some(Instant::now() + Duration::from_secs(2)),
                    )
                    .unwrap()
                );
                let mut reply = [0; 7];
                ssh_output.read_exact(&mut reply).unwrap();
                assert_eq!(&reply, b"waiting");
            }

            // A lost SSH output reader must withdraw the connection even
            // while an operation is queued and the daemon writes nothing.
            drop(ssh_output);
            settled
                .recv_timeout(Duration::from_secs(2))
                .expect("SSH output closure left the queued operation connected")
                .unwrap();
            worker.join().unwrap();
            if !half_close {
                assert_eq!(daemon.read(&mut [0]).unwrap(), 0);
            }
            assert!(daemon.write_all(b"late response").is_err());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn ssh_stdio_preserves_a_daemon_connection_reset() {
        use std::io::Write;

        let (mut bridge, daemon) = UnixStream::pair().unwrap();
        bridge.write_all(b"unread request").unwrap();
        drop(daemon);
        let (stdin, _ssh_input) = crate::descriptor::pipe(false).unwrap();
        let (_ssh_output, stdout) = crate::descriptor::pipe(false).unwrap();

        let error =
            relay_stdio(bridge, fs::File::from(stdin), &mut fs::File::from(stdout)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
    }

    #[test]
    fn ssh_forwarding_drop_reaps_child_and_unblocks_pipe_workers() {
        let child = Command::new("/bin/sleep")
            .arg("30")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id();
        let (mut client, server) = UnixStream::pair().unwrap();
        // Before the guard closes the other end: Darwin refuses socket
        // options on a stream whose peer has shut down.
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let forwarding = start_fixture(child, server, None).unwrap();
        let start = Instant::now();
        drop(forwarding);
        assert!(start.elapsed() < Duration::from_secs(2));
        use std::io::Read;
        assert_eq!(client.read(&mut [0]).unwrap(), 0);
        // SAFETY: this exact child PID is queried without waiting or sending a
        // signal. ECHILD proves the guard has already reaped it.
        assert_eq!(
            unsafe { libc::waitpid(pid as libc::pid_t, std::ptr::null_mut(), libc::WNOHANG) },
            -1
        );
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
    }

    #[test]
    fn ssh_forwarding_setup_failure_reaps_child() {
        let child = Command::new("/bin/sleep")
            .arg("30")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        let (_client, server) = UnixStream::pair().unwrap();
        assert!(start_fixture(child, server, None).is_err());
        // SAFETY: query only the child we created; no signal or blocking wait.
        assert_eq!(
            unsafe { libc::waitpid(pid as libc::pid_t, std::ptr::null_mut(), libc::WNOHANG) },
            -1
        );
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
    }

    #[test]
    fn a_home_relative_executable_is_expanded_by_the_devices_shell() {
        let read = |executable: &str| {
            let output = std::process::Command::new("sh")
                .args([
                    "-c",
                    &format!("printf %s {}", remote_executable(executable)),
                ])
                .env("HOME", "/home/a b")
                .output()
                .unwrap();
            String::from_utf8(output.stdout).unwrap()
        };
        assert_eq!(read("~/.local/bin/it's"), "/home/a b/.local/bin/it's");
        // Only a leading `~/` is the device's home; anything else is literal.
        assert_eq!(read("/opt/~/$HOME"), "/opt/~/$HOME");
        assert_eq!(read("~user/cagents"), "~user/cagents");
    }

    #[test]
    fn streams_multiplex_over_a_private_master_and_spill_to_the_next() {
        let device = Device {
            name: "build-host".into(),
            host: "user@build-host".into(),
            executable: "/home/a b/cagents".into(),
        };
        let directory = tempfile::tempdir().unwrap();
        let transport = fixture_transport(device, directory.path().to_path_buf());
        let arguments = |control| {
            bridge_command(&transport, control)
                .get_args()
                .map(|argument| argument.to_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        let plain = arguments(None);
        assert!(!plain.iter().any(|argument| argument.contains("Control")));
        assert_eq!(
            plain[plain.len() - 3..],
            ["--", "user@build-host", "'/home/a b/cagents' daemon bridge"]
        );
        let directory = Path::new("/run/user/1000/cagents/device-0123456789ab");
        let control = control_path(directory, 0).unwrap();
        assert_eq!(control, "/run/user/1000/cagents/device-0123456789ab/ssh-0");
        let multiplexed = arguments(Some(&control));
        // Options precede `--`, so the host can never be read as one.
        assert_eq!(
            multiplexed[multiplexed.len() - 3..],
            plain[plain.len() - 3..]
        );
        assert_eq!(
            multiplexed[plain.len() - 3..multiplexed.len() - 3],
            [
                "-o",
                "ControlMaster=auto",
                "-o",
                "ControlPath=/run/user/1000/cagents/device-0123456789ab/ssh-0",
                "-o",
                "ControlPersist=60"
            ]
        );
        // Unusable control paths fall back to one connection per stream.
        let long = Path::new("/run").join("x".repeat(90));
        assert_eq!(control_path(&long, 0), None);
        assert_eq!(control_path(Path::new("/run/user/a b"), 0), None);
        assert_eq!(control_path(Path::new("/run/user/%h"), 0), None);

        let pool = Arc::new(Mutex::new(Vec::new()));
        let mut slots = (0..=STREAMS_PER_MASTER)
            .map(|_| Slot::acquire(&pool).0)
            .collect::<Vec<_>>();
        assert_eq!(slots.pop().unwrap().index, 1);
        assert!(slots.iter().all(|slot| slot.index == 0));
        slots.pop();
        assert_eq!(Slot::acquire(&pool).0.index, 0);
    }
    /// A multiplexed session's SSH joins the master shared for its
    /// destination; only a session that leads may become that master, in a
    /// scope of its own, and the master it starts always ends a bounded time
    /// after its last session. A session on its own adds no control options,
    /// so the user's own apply. No command built here ever lets a master
    /// persist without a bound.
    #[test]
    fn a_session_shares_a_master_that_persists_for_a_bounded_time() {
        use shared_ssh::{Master, Route};
        // SSH's arguments, after any scope it starts in.
        let arguments = |command: Command| {
            let mut arguments = command
                .get_args()
                .map(|argument| argument.to_str().unwrap().to_owned())
                .collect::<Vec<_>>();
            if command.get_program() == "systemd-run" {
                let ssh = arguments
                    .windows(2)
                    .position(|pair| pair == ["--", "ssh"])
                    .expect("the scope runs SSH");
                let scope = arguments.drain(..ssh + 2).collect::<Vec<_>>();
                assert!(scope.iter().any(|argument| argument == "--scope"));
                assert!(scope.iter().any(|argument| argument == "--user"));
            } else {
                assert_eq!(command.get_program(), "ssh");
            }
            arguments
        };
        let master = Master {
            control: "/run/user/1000/cagents/ssh/0123456789ab-2".into(),
            generation: 2,
        };
        let lead = Route::Lead(master.clone());
        assert_eq!(
            session_ssh(&lead).get_program(),
            if cfg!(target_os = "linux") {
                "systemd-run"
            } else {
                "ssh"
            }
        );
        if cfg!(target_os = "linux") {
            // The scope comes from the user's own manager, whatever runtime
            // directory this process has; SSH in it gets this process's back.
            let scope = session_ssh(&lead);
            let environment = scope.get_envs().collect::<Vec<_>>();
            let manager = crate::user_runtime::user_manager_runtime();
            assert!(environment.contains(&(
                std::ffi::OsStr::new("XDG_RUNTIME_DIR"),
                Some(manager.as_os_str())
            )));
            assert!(
                environment.contains(&(std::ffi::OsStr::new("DBUS_SESSION_BUS_ADDRESS"), None))
            );
            if let Some(own) = std::env::var_os("XDG_RUNTIME_DIR") {
                let mut setting = std::ffi::OsString::from("--setenv=XDG_RUNTIME_DIR=");
                setting.push(own);
                assert!(scope.get_args().any(|argument| argument == setting));
            }
        }
        let plain = arguments(plain_ssh());
        let options = |command: Command| arguments(command)[plain.len()..].to_vec();
        assert_eq!(
            options(session_ssh(&lead)),
            [
                "-o",
                "ControlMaster=auto",
                "-o",
                "ControlPath=/run/user/1000/cagents/ssh/0123456789ab-2",
                "-o",
                &format!(
                    "ControlPersist={}",
                    shared_ssh::SHARED_MASTER_PERSIST_SECONDS
                )
            ]
        );
        // A session that joins rides a master that listens, and never starts
        // one.
        assert_eq!(
            options(session_ssh(&Route::Join(master.clone()))),
            [
                "-o",
                "ControlMaster=no",
                "-o",
                "ControlPath=/run/user/1000/cagents/ssh/0123456789ab-2"
            ]
        );
        assert!(options(session_ssh(&Route::Alone)).is_empty());
        assert!(!plain.iter().any(|argument| argument.contains("Control")));

        let persist = |command: Command| {
            let arguments = arguments(command);
            let master = arguments
                .iter()
                .any(|argument| argument == "ControlMaster=auto");
            let persist = arguments
                .iter()
                .find_map(|argument| argument.strip_prefix("ControlPersist="))
                .map(|seconds| seconds.parse::<u32>().unwrap());
            assert_eq!(master, persist.is_some(), "{arguments:?}");
            persist
        };
        let control = master.control.as_str();
        for command in [
            session_ssh(&lead),
            session_ssh(&Route::Join(master.clone())),
            session_ssh(&Route::Alone),
            ssh(Some(control)),
            ssh(None),
        ] {
            assert!(
                persist(command).is_none_or(|seconds| (1..=300).contains(&seconds)),
                "a master must end within minutes of its last session"
            );
        }
    }
    #[test]
    fn default_remote_bridge_finds_the_installed_link_after_path() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("remote home");
        let path = root.path().join("path");
        let installed = home.join(".local/bin");
        fs::create_dir(&path).unwrap();
        fs::create_dir_all(&installed).unwrap();
        let executable = |directory: &Path, body: &str| {
            let target = directory.join("cagents");
            fs::write(&target, body).unwrap();
            fs::set_permissions(target, fs::Permissions::from_mode(0o700)).unwrap();
        };
        executable(&installed, "#!/bin/sh\nprintf 'installed %s\\n' \"$*\"\n");
        let bridge = |configured: &str| {
            Command::new("/bin/sh")
                .args([
                    "-c",
                    &remote_cli_command(configured, "--no-start daemon bridge"),
                ])
                .env_clear()
                .env("HOME", &home)
                .env("PATH", &path)
                .output()
                .unwrap()
        };
        let found = bridge(DEFAULT_EXECUTABLE);
        assert!(found.status.success(), "{found:?}");
        assert_eq!(found.stdout, b"installed --no-start daemon bridge\n");
        let missing = bridge("custom-cagents");
        assert_eq!(missing.status.code(), Some(127));
        assert!(missing.stdout.is_empty());

        executable(
            &path,
            "#!/bin/sh\nprintf 'from PATH %s\\n' \"$*\"\nexit 127\n",
        );
        let selected = bridge(DEFAULT_EXECUTABLE);
        assert_eq!(selected.status.code(), Some(127));
        assert_eq!(selected.stdout, b"from PATH --no-start daemon bridge\n");
    }

    #[test]
    fn remote_command_quotes_executable_and_rejects_options() {
        assert_eq!(quote("/home/a'b/cagents"), "'/home/a'\\''b/cagents'");
        assert!(
            validate(&Device {
                name: "build-host".into(),
                host: "-oProxyCommand=evil".into(),
                executable: default_executable()
            })
            .is_err()
        );
        assert!(
            validate(&Device {
                name: "local".into(),
                host: "build-host".into(),
                executable: default_executable()
            })
            .is_err()
        );
        assert!(
            validate(&Device {
                name: "build-host".into(),
                host: "user@build-host".into(),
                executable: default_executable()
            })
            .is_ok()
        );
    }
}
