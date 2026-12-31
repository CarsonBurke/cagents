mod account_lifecycle;
mod account_refresh;
#[cfg(test)]
mod account_remote_tests;
#[cfg(all(test, target_os = "linux"))]
mod account_removal_contract_tests;
#[cfg(test)]
mod account_restore_tests;
#[cfg(test)]
pub(crate) use account_lifecycle::Reservation as AccountReservation;
mod activity;
#[cfg(all(test, target_os = "linux"))]
mod agent_console_capacity_contract;
mod agent_execution;
mod automations;
mod browser_cdp;
mod candidates;
mod chat;
mod chat_activity;
mod checkout_watch;
mod client;
mod commands;
mod control_gate;
mod damaged;
mod delivery;
mod device_stats;
mod device_trust;
#[cfg(all(test, target_os = "linux"))]
mod exit_drain_tests;
mod file_revision;
#[cfg(debug_assertions)]
mod fixture_close_refusal;
#[cfg(debug_assertions)]
mod fixture_hold;
#[cfg(debug_assertions)]
mod fixture_startup_recovery;
#[cfg(test)]
mod fixture_test;
mod kept;
mod lifecycle;
mod lock;
mod model;
mod network;
pub mod next_version;
mod notifications;
mod on_copies;
mod parting;
mod phone_access;
mod private_store;
#[cfg(all(test, target_os = "linux"))]
mod provider_shutdown_tests;
mod provider_status;
mod provider_update;
#[cfg(all(
    test,
    target_os = "linux",
    target_env = "gnu",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod provider_update_contract;
mod recovery_admission;
mod sandbox_approvals;
mod schedules;
mod service;
#[cfg(all(test, target_os = "linux"))]
mod shutdown_tests;
mod state;
mod steps;
mod taking_up;
pub(crate) mod torture_fault;
#[doc(hidden)]
pub use torture_fault::init_from_env as init_torture_fault_from_env;
mod transcript_prune;
mod try_out;
mod unfinished;
mod update_board;
mod update_recovery;
#[cfg(all(test, target_os = "linux"))]
#[path = "../../../../tests/support/user_fixture.rs"]
mod user_fixture;
mod wake;
mod work;
mod workspace;
mod worktree_creation;
mod worktree_removal;

use std::{
    fs, io,
    net::Shutdown,
    os::unix::fs::PermissionsExt,
    os::unix::net::{UnixListener, UnixStream},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use thiserror::Error;

use crate::{
    daemon::{self, HostLease, PlatformError, RuntimePaths},
    supervisor::{self, Supervision},
    terminal_ipc::{
        PROTOCOL_VERSION, ProtocolError, ProtocolErrorCode, ServerEnvelope, ServerMessage,
        write_frame,
    },
};

pub(crate) use self::state::SharedHost;
use self::{state::HostState, taking_up::Reception};

// A card, a chat and every CLI or tray invocation each hold their own
// connection for its lifetime, so this must never be the limit that binds
// before `MAX_TERMINALS`: at 32 the 33rd card was refused with a bare EOF and
// reported a lost daemon. A connection costs a reader thread, a writer thread,
// one `DEFAULT_CLIENT_QUEUE_CAPACITY` queue that is empty while idle, and up to
// MAX_CLIENT_FRAME_BYTES of read scratch while a request is in flight. Two
// connections per terminal plus headroom for CLI and tray clients bounds the
// steady-state cost at a few thousand mostly-parked threads; the peer is
// already restricted to this uid, so the frame-scratch ceiling is a resource
// bound on the user's own processes, not a trust boundary.
const MAX_ACTIVE_CLIENTS: usize = 2 * state::MAX_TERMINALS + 64;
// The terminal limit, not the connection limit, must be what an operator hits.
const _: () = assert!(MAX_ACTIVE_CLIENTS > state::MAX_TERMINALS);

struct ClientCapacity {
    active: Arc<AtomicUsize>,
    limit: usize,
}

impl ClientCapacity {
    fn new(limit: usize) -> Self {
        Self {
            active: Arc::new(AtomicUsize::new(0)),
            limit,
        }
    }

    fn try_acquire(&self) -> Option<ClientPermit> {
        let mut active = self.active.load(Ordering::Acquire);
        loop {
            if active >= self.limit {
                return None;
            }
            match self.active.compare_exchange_weak(
                active,
                active + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    return Some(ClientPermit {
                        active: Arc::clone(&self.active),
                    });
                }
                Err(observed) => active = observed,
            }
        }
    }
}

struct ClientPermit {
    active: Arc<AtomicUsize>,
}

impl Drop for ClientPermit {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::Release);
    }
}

fn reap_finished(clients: &mut Vec<JoinHandle<()>>) {
    let mut index = 0;
    while index < clients.len() {
        if clients[index].is_finished() {
            let handle = clients.swap_remove(index);
            if handle.join().is_err() {
                tracing::warn!("cagents daemon client thread panicked");
            }
        } else {
            index += 1;
        }
    }
}

/// A refused peer is not reading yet; never let it stall the accept loop.
const REFUSAL_WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

/// Tells a peer refused for capacity why, before hanging up.
///
/// Closing the socket without a frame made a capacity refusal
/// indistinguishable from a dead daemon: the client retried, timed out, and
/// reported that the daemon connection had been lost.
fn refuse_at_capacity(host: &SharedHost, mut stream: UnixStream, capacity: &ClientCapacity) {
    tracing::warn!(
        active = capacity.active.load(Ordering::Acquire),
        limit = capacity.limit,
        "refused cagents daemon client at capacity"
    );
    let proof = host
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .proof()
        .clone();
    if stream
        .set_write_timeout(Some(REFUSAL_WRITE_TIMEOUT))
        .is_ok()
    {
        let _ = write_frame(
            &mut stream,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: None,
                proof,
                message: ServerMessage::Error(ProtocolError::new(
                    ProtocolErrorCode::QueueFull,
                    format!(
                        "the cagents daemon already serves its maximum of {} client connections; \
                         close some cards or chats before opening another",
                        capacity.limit
                    ),
                    false,
                )),
            },
        );
    }
    let _ = stream.shutdown(Shutdown::Both);
}

fn accept_client(
    listener: &UnixListener,
    host: &SharedHost,
    next_client_id: &AtomicU64,
    capacity: &ClientCapacity,
    clients: &mut Vec<JoinHandle<()>>,
    #[cfg(all(test, target_os = "linux"))] fixture_user: Option<&FixtureUser>,
) -> io::Result<()> {
    let (stream, _peer_address) = crate::descriptor::accept(listener)?;
    match daemon::peer_uid(&stream) {
        Ok(uid) if uid == daemon::current_uid() => {}
        Ok(uid) => {
            tracing::warn!(peer_uid = uid, "rejected cagents daemon peer");
            let _ = stream.shutdown(Shutdown::Both);
            return Ok(());
        }
        Err(error) => {
            tracing::warn!(%error, "could not authenticate cagents daemon peer");
            let _ = stream.shutdown(Shutdown::Both);
            return Ok(());
        }
    }
    let Some(permit) = capacity.try_acquire() else {
        refuse_at_capacity(host, stream, capacity);
        return Ok(());
    };
    let client_id = next_client_id.fetch_add(1, Ordering::Relaxed);
    let client_host = Arc::clone(host);
    #[cfg(all(test, target_os = "linux"))]
    let same_process_fixture = exit_drain_tests::take_fixture_client(&_peer_address);
    #[cfg(all(test, target_os = "linux"))]
    let fixture_user = fixture_user.cloned();
    match thread::Builder::new()
        .name(format!("cagentsd-client-{client_id}"))
        .spawn(move || {
            #[cfg(all(test, target_os = "linux"))]
            match fixture_user {
                _ if same_process_fixture => {
                    client::serve_fixture_user(stream, client_id, client_host)
                }
                Some(admits) => {
                    client::serve_with_fixture_user(stream, client_id, client_host, |peer| {
                        admits(peer)
                    });
                }
                None => client::serve(stream, client_id, client_host),
            }
            #[cfg(not(all(test, target_os = "linux")))]
            client::serve(stream, client_id, client_host);
            // Free the slot before the wake, so its next peer can be admitted.
            drop(permit);
            daemon::wake();
        }) {
        Ok(client) => clients.push(client),
        Err(error) => tracing::warn!(%error, "could not start cagents daemon client"),
    }
    Ok(())
}

#[derive(Debug, Error)]
pub enum HostError {
    #[error("cagents daemon platform setup failed: {0}")]
    Platform(String),
    #[error("cagents daemon I/O failed: {0}")]
    Io(#[from] io::Error),
    /// Another runtime directory's daemon serves this instance's saved data.
    #[error("{0}")]
    StateInUse(crate::instance::state_claim::StateInUse),
    /// The saved data holds an update's checkpoint from another boot that
    /// another computer saved, or that can't be replayed any more and isn't
    /// shown to be this computer's.
    #[error("{}", crate::terminal::HostedTerminalStartError::UpdateFromAnotherBoot)]
    UpdateFromAnotherBoot,
    /// Only a newer release can use the shared workspace store.
    #[error("{why} (schema {schema})", why = crate::terminal::HostedTerminalStartError::NewerStore, schema = .0)]
    NewerStore(u32),
}

impl HostError {
    /// What the daemon exits with, by which who started it can tell why.
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::NewerStore(_) => daemon::NEWER_STORE_EXIT,
            _ => 1,
        }
    }
}

impl From<PlatformError> for HostError {
    fn from(error: PlatformError) -> Self {
        Self::Platform(error.to_string())
    }
}

pub use try_out::{Outcome as TriedOut, try_back, try_out};

pub use on_copies::start_in;

/// Private retained-provider owner mode. Invoke before ordinary daemon setup;
/// its captured account context and cleanup status belong to the launch owner.
pub fn run_retained_actor_helper() -> Option<Result<std::process::ExitCode, String>> {
    crate::chat::runtime::run_retained_helper_if_requested()
}

/// Dedicated precheck owners must enter before tracing or runtime threads are
/// started: their descendant cleanup relies on being the sole child reaper.
pub fn run_automation_helper() -> Option<Result<(), String>> {
    automations::helper_entry()
}

/// Fills this instance's empty workspace-model store from a fixture plan and
/// returns what it wrote as one JSON line. Refused by production builds and
/// while a daemon runs. See docs/fixture-workspace.md.
pub fn seed_fixture_workspace(plan: &std::path::Path) -> Result<String, String> {
    #[cfg(any(debug_assertions, feature = "development"))]
    {
        let seeded = model::fixture_seed::seed(plan)?;
        serde_json::to_string(&seeded).map_err(|error| error.to_string())
    }
    #[cfg(not(any(debug_assertions, feature = "development")))]
    {
        let _ = plan;
        Err(crate::fixture_workspace::refusal())
    }
}

mod upgrade_inspect;
pub fn run_upgrade_inspection_helper() -> Option<Result<(), String>> {
    upgrade_inspect::entry()
}

#[cfg(all(test, target_os = "linux"))]
type FixtureUser = Arc<dyn Fn(daemon::PeerCredentials) -> bool + Send + Sync>;

/// Holds launch exclusion until the daemon listener is ready.
pub struct DaemonAdmission {
    _guard: crate::instance::DaemonAdmissionGuard,
    lease: Option<std::fs::File>,
    retirement_owned_by_updater: bool,
    #[cfg(target_os = "linux")]
    workspace_candidate: Option<std::path::PathBuf>,
    replaced_current: Option<String>,
    standby: Option<daemon::standby::Activated>,
    supervision: Supervision,
    #[cfg(all(test, target_os = "linux"))]
    fixture_user: Option<FixtureUser>,
    #[cfg(test)]
    fixture_provider_scheduler: bool,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct StartupPublication {
    publication: Option<crate::update::LocalPublication>,
    _admission: DaemonAdmission,
    #[cfg(target_os = "macos")]
    recovered: Option<InstalledRestoration>,
}

#[cfg(target_os = "macos")]
enum InstalledRestoration {
    Prepared(crate::upgrade::recovery::RecoveryRecord),
    Ready {
        admission: crate::upgrade::recovery::ReadyAdmission,
        restored: state::RestoredUpgrade,
    },
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn publish_restored_selection(host: &SharedHost, pending: &mut Option<StartupPublication>) {
    if pending.is_none() {
        return;
    }
    use crate::terminal_ipc::StartupState;
    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
    let readiness = state.startup_state_before_publication();
    if matches!(readiness, StartupState::Restoring { .. }) {
        return;
    }
    let publication = pending.take().unwrap();
    // Linux keeps its established matched inspection route for retained work.
    #[cfg(target_os = "linux")]
    let mut refresh_editor_mime = None;
    #[cfg(target_os = "linux")]
    let result = publication
        .publication
        .expect("Linux publication requires a prepared selector")
        .publish()
        .map(|refresh| refresh_editor_mime = refresh)
        .map_err(|error| error.to_string());
    #[cfg(target_os = "macos")]
    let result = (|| {
        if readiness != StartupState::Ready {
            return Err("The replacement retained the original owners for inspection".into());
        }
        let recovered = publication
            .recovered
            .ok_or("The replacement did not settle the original checkpoint")?;
        let terminals = state.list_with_lineage(0);
        match &recovered {
            InstalledRestoration::Prepared(record) => {
                let chats = update_recovery::live_chat_descriptors(&state);
                record.verify_live_inventory(state.proof(), &terminals, &chats)
            }
            InstalledRestoration::Ready {
                admission,
                restored,
            } => {
                let chats = chat::chat_list_inventory(&state);
                if chats.iter().any(|session| {
                    state.chats.get(&session.id).is_none_or(|record| {
                        record.handle().is_completed() || !record.handle().owns_work()
                    })
                }) {
                    return Err("An original conversation has not finished resuming".into());
                }
                admission.verify_live_inventory(
                    state.proof(),
                    &terminals,
                    &chats,
                    &Default::default(),
                )?;
                let digest = restored.checkpoint_digest_for_removal();
                if admission.is_held_return() {
                    admission.finish_held_return(
                        digest.ok_or("The held return did not restore the exact checkpoint")?,
                    )
                } else {
                    admission.remember_cutover(state.proof(), digest, false)
                }
            }
        }?;
        if let Some(publication) = publication.publication {
            publication.publish().map_err(|error| error.to_string())?;
        }
        if let InstalledRestoration::Ready {
            admission,
            mut restored,
        } = recovered
        {
            if admission.is_held_return() {
                restored.finish_archived_locked(&mut state);
            } else {
                restored.finish_locked(&mut state)?;
            }
        }
        Ok::<_, String>(())
    })();
    if let Err(error) = result {
        let detail = format!("Could not select the restored application: {error}");
        state.retain_startup_recovery(detail.clone());
        tracing::error!(%detail, "restored startup owners were kept");
    }
    state.set_publishing_startup(false);
    state.recheck_history_readers();
    #[cfg(target_os = "linux")]
    {
        drop(state);
        drop(publication._admission);
        if let Some(refresh) = refresh_editor_mime
            && let Err(error) = std::thread::Builder::new()
                .name("cagents-editor-mime".into())
                .spawn(refresh)
        {
            tracing::warn!(%error, "Could not schedule Ceditor file association refresh");
        }
    }
}

#[cfg(target_os = "macos")]
fn select_parked_terminals(
    host: &SharedHost,
    admission: &crate::upgrade::recovery::ReadyAdmission,
    publication: crate::update::LocalPublication,
    checkpoint: &crate::upgrade::handoff::Checkpoint,
) -> Result<(), String> {
    let (terminals, proof) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        (state.parked_update_inventory()?, state.proof().clone())
    };
    admission.verify_parked_terminals(&terminals)?;
    if !state::parked_native_roster_matches(checkpoint, &proof)? {
        return Err("An original retained conversation lost custody before selection".into());
    }
    if daemon::termination_requested() {
        return Err("The daemon was stopped before selecting the installed update".into());
    }
    admission.remember_cutover(admission.successor(), None, true)?;
    if daemon::termination_requested() {
        return Err("The daemon was stopped before selecting the installed update".into());
    }
    publication.publish().map_err(|error| error.to_string())
}

#[cfg(target_os = "macos")]
fn activate_parked_terminals(
    host: &SharedHost,
    admission: Option<&crate::upgrade::recovery::ReadyAdmission>,
    mut installed: update_recovery::ParkedInstalledReady,
    mut serve_status: impl FnMut(std::time::Instant) -> io::Result<()>,
) -> Result<(), String> {
    if let Some(admission) = admission {
        admission
            .begin_workspace_restore()
            .map_err(|error| error.to_string())?;
    }
    host.lock()
        .unwrap_or_else(|p| p.into_inner())
        .grant_parked_update()?;
    let wait_budget = std::time::Duration::from_secs(10);
    let mut await_receipt = |deadline| {
        if daemon::termination_requested() || std::time::Instant::now() >= deadline {
            return Err("Original terminal promotion or final screen remains unconfirmed".into());
        }
        // Promotion and completed-screen receipts wake the daemon.
        serve_status(deadline).map_err(|error| error.to_string())
    };
    let deadline = std::time::Instant::now() + wait_budget;
    loop {
        let settled = {
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            state.parked_update_promotions_confirmed()?
                && state.parked_terminal_results()?.is_some()
        };
        if settled {
            break;
        }
        await_receipt(deadline)?;
    }
    update_recovery::finish_parked_ready(host, installed.capture, &installed.checkpoint)?;
    save_abandoned_identities(host);
    workspace::adopt_foreign_panes(host);
    save_agent_pane_identities(host);
    let deadline = std::time::Instant::now() + wait_budget;
    let (mut state, terminals, completed) = loop {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let terminals = state.list_with_lineage(0);
        if let Some(completed) = state.parked_terminal_results()? {
            break (state, terminals, completed);
        }
        drop(state);
        await_receipt(deadline)?;
    };
    let chats = chat::chat_list_inventory(&state);
    if chats.iter().any(|session| {
        state
            .chats
            .get(&session.id)
            .is_none_or(|record| record.handle().is_completed() || !record.handle().owns_work())
    }) {
        return Err("An original retained conversation is not ready".into());
    }
    if let Some(admission) = admission {
        admission.verify_live_inventory(state.proof(), &terminals, &chats, &completed)?;
    } else {
        crate::update::verify_selected_parked_inventory(
            state.proof(),
            &terminals,
            &chats,
            &completed,
        )
        .map_err(|error| error.to_string())?;
    }
    installed.restored.finish_locked(&mut state)
}

fn acknowledge_standby(standby: Option<daemon::standby::Activated>) {
    if let Some(standby) = standby
        && let Err(error) = standby.started()
    {
        // The host owns the restored state even after the coordinator exits.
        tracing::warn!(%error, "replacement daemon startup acknowledgement was not delivered");
    }
}

impl DaemonAdmission {
    #[doc(hidden)]
    pub fn with_update_standby(mut self, standby: Option<daemon::standby::Activated>) -> Self {
        self.standby = standby;
        self
    }
}

/// How long a starting daemon waits for the launch fence when another
/// admission or a starting window holds it, or when its supervisor started it
/// again. Another daemon that is starting may hold it for as long as it waits
/// for the lease.
const SUCCESSOR_PATIENCE: Duration = Duration::from_secs(10);

fn wait_for_daemon_admission<T>(
    mut acquire: impl FnMut() -> io::Result<T>,
    waits_for_updates: bool,
    patience: Duration,
    mut may_wait: impl FnMut() -> bool,
) -> io::Result<T> {
    // A starting daemon, a worktree removal, or a starting window can hold the
    // launch fence briefly before the daemon lease is taken. Wait those out
    // instead of exiting early. Only a daemon whose supervisor would start it
    // again waits for an update too; the others fail at once.
    let deadline = Instant::now() + patience;
    loop {
        match acquire() {
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock
                    && Instant::now() < deadline
                    && !daemon::termination_requested()
                    && (waits_for_updates
                        || (!crate::instance::is_update_in_progress(&error) && may_wait())) =>
            {
                thread::sleep(Duration::from_millis(20));
            }
            admission => break admission,
        }
    }
}

/// Authenticate startup authority before diagnostics or runtime threads exist.
///
/// # Safety
/// Call from the single-threaded entry point: this clears inherited authority
/// markers so later terminal children cannot inherit a consumed descriptor.
pub unsafe fn prepare_daemon_admission(
    #[cfg(target_os = "macos")] standby: Option<&daemon::standby::Activated>,
    mut supervision: Supervision,
) -> Result<DaemonAdmission, HostError> {
    use crate::instance::DaemonAdmissionGuard;
    let mut passed = supervision.take_fence();
    #[cfg(target_os = "macos")]
    let supervised = if let Some(successor) = supervision.successor() {
        let paths = RuntimePaths::discover()?;
        successor.validate_lease(&paths)?;
        true
    } else {
        false
    };
    let acquire = || {
        #[cfg(target_os = "macos")]
        if let Some(standby) = standby {
            return DaemonAdmissionGuard::acquire_for_standby(standby);
        }
        #[cfg(target_os = "macos")]
        if supervised {
            return DaemonAdmissionGuard::acquire_supervised(&mut passed);
        }
        DaemonAdmissionGuard::acquire_after_retryable(&mut passed)
    };
    let admission = wait_for_daemon_admission(
        acquire,
        // An update that ended the supervisor with the daemon before this one
        // waits for the place this one has.
        supervision
            .successor()
            .is_some_and(supervisor::Successor::has_supervisor),
        SUCCESSOR_PATIENCE,
        crate::instance::admission_may_wait_for_fence,
    )?;
    // The authenticated inherited launch fence belongs to the updater until
    // it has reopened and verified every saved window. A plain cold start owns
    // its own post-Ready completion instead.
    let retirement_owned_by_updater = std::env::var_os(crate::instance::INSTALL_GUARD_ENV)
        .is_some()
        || crate::upgrade::recovery::has_inherited_receipt()?;
    #[cfg(target_os = "linux")]
    let workspace_candidate =
        std::env::var_os(crate::install_guard::INSTALL_CANDIDATE_DAEMON_ENV).map(Into::into);
    let replaced_current = std::env::var(crate::install::REPLACED_CURRENT_ENV)
        .ok()
        .filter(|name| !name.is_empty());
    // SAFETY: the caller guarantees that no other thread accesses environment.
    unsafe {
        std::env::remove_var(crate::instance::DAEMON_FENCE_ENV);
        std::env::remove_var(crate::instance::INSTALL_GUARD_ENV);
        #[cfg(target_os = "linux")]
        std::env::remove_var(crate::install_guard::INSTALL_CANDIDATE_DAEMON_ENV);
        std::env::remove_var(crate::install::REPLACED_CURRENT_ENV);
        crate::instance::take_daemon_at_boot_marker();
    }
    // SAFETY: this is still the single-threaded entry point.
    let lease = unsafe { daemon::lease_handoff::take_inherited_lease()? };
    Ok(DaemonAdmission {
        _guard: admission,
        lease,
        retirement_owned_by_updater,
        #[cfg(target_os = "linux")]
        workspace_candidate,
        replaced_current,
        standby: None,
        supervision,
        #[cfg(all(test, target_os = "linux"))]
        fixture_user: None,
        #[cfg(test)]
        fixture_provider_scheduler: false,
    })
}

/// How often the daemon reclaims runtime-directory space that its chats no
/// longer need. The directory is RAM-backed, so leaving this to the next
/// daemon start lets a long-running daemon hold it for days.
const RUNTIME_COLLECT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// How often the daemon removes the temporary directories of Codex processes
/// that have ended. What an agent leaves in one can be large, and `/tmp` is
/// usually RAM-backed.
const CODEX_TEMP_SWEEP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// How often the daemon stops session scopes that are empty but still loaded.
const SCOPE_COLLECT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// How long after the daemon is ready to wait before running deferred startup
/// maintenance sweeps that scan temporary storage or contact the user manager.
const DEFERRED_MAINTENANCE_DELAY: Duration = Duration::from_secs(60);

const DAILY_COLLECTION_INTERVAL: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);
const TRANSCRIPT_COLLECTION_RETRY: std::time::Duration = std::time::Duration::from_secs(60);

/// Stops deferred startup maintenance waits when the daemon begins draining or
/// exits. Workers stay detached so dropping this never blocks shutdown on an
/// active sweep.
struct DeferredMaintenance {
    wake: Arc<wake::Wake>,
}

impl DeferredMaintenance {
    fn wake(&self) -> Arc<wake::Wake> {
        Arc::clone(&self.wake)
    }
}

impl Drop for DeferredMaintenance {
    fn drop(&mut self) {
        self.wake.stop();
    }
}

fn wait_for_deferred_maintenance(wake: &wake::Wake, delay: Duration) -> bool {
    if daemon::termination_requested() {
        return false;
    }
    let Some(generation) = wake.generation() else {
        return false;
    };
    if delay.is_zero() {
        return true;
    }
    wake.wait(generation, Some(delay)) && !daemon::termination_requested()
}

fn start_deferred_maintenance() -> DeferredMaintenance {
    let wake = Arc::new(wake::Wake::default());
    // There can be thousands, and nothing waits for them.
    let mut codex_temp = daemon::codex_temp::Sweep::default();
    if let Err(error) = start_deferred_collection_with(
        "cagents-codex-temp",
        "unused Codex temporary directories",
        Arc::clone(&wake),
        DEFERRED_MAINTENANCE_DELAY,
        CODEX_TEMP_SWEEP_INTERVAL,
        move || codex_temp.run(),
    ) {
        tracing::warn!(%error, "unused Codex temporary directories were not collected");
    }
    // An empty session scope stays loaded in the user manager until it exits.
    // Enrollment withdraws its own, but a manager too slow to answer can
    // outlast that, and earlier versions left them too.
    if let Err(error) = start_deferred_collection_with(
        "cagents-scope-collect",
        "empty session scopes",
        Arc::clone(&wake),
        DEFERRED_MAINTENANCE_DELAY,
        SCOPE_COLLECT_INTERVAL,
        crate::daemon::process_scope::collect_empty_scopes,
    ) {
        tracing::warn!(%error, "empty session scopes were not collected");
    }
    DeferredMaintenance { wake }
}

fn start_transcript_collection(
    host: std::sync::Weak<state::HostLock>,
    wake: Arc<wake::Wake>,
    initial_delay: Duration,
) -> io::Result<()> {
    use crate::chat::protocol::{TranscriptPrune, prune_saved_transcripts};

    let mut next_wait = initial_delay;
    let mut failures = service::Backoff::new(TRANSCRIPT_COLLECTION_RETRY);
    service::spawn(
        "cagents-transcript-collect",
        TRANSCRIPT_COLLECTION_RETRY,
        move || {
            if !wait_for_deferred_maintenance(&wake, next_wait) {
                return service::Next::Stop;
            }
            let Some(host) = host.upgrade() else {
                return service::Next::Stop;
            };
            let result = service::attempt("saved transcript cleanup", || {
                prune_saved_transcripts(|| chat::hosted_transcript_sessions(&host))
                    .map_err(|error| error.to_string())
            });
            drop(host);
            next_wait = match result {
                Ok(status) => {
                    failures.succeed();
                    match status {
                        TranscriptPrune::Complete => DAILY_COLLECTION_INTERVAL,
                        TranscriptPrune::Deferred => TRANSCRIPT_COLLECTION_RETRY,
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, "saved transcripts were not pruned");
                    failures.fail()
                }
            };
            service::Next::Continue
        },
    )
    .map(drop)
}

/// Collects `what` again and again. Collecting waits on the user manager or
/// looks at every process, so it runs beside the daemon, for as long as the
/// process lives.
fn start_deferred_collection_with(
    name: &'static str,
    what: &'static str,
    wake: Arc<wake::Wake>,
    initial_delay: Duration,
    interval: Duration,
    mut collect: impl FnMut() -> io::Result<usize> + Send + 'static,
) -> io::Result<JoinHandle<()>> {
    let mut next_wait = initial_delay;
    let mut failures = service::Backoff::new(interval);
    service::spawn(name, interval, move || {
        if !wait_for_deferred_maintenance(&wake, next_wait) {
            return service::Next::Stop;
        }
        match service::attempt(name, || collect().map_err(|error| error.to_string())) {
            Ok(collected) => {
                failures.succeed();
                next_wait = interval;
                if collected > 0 {
                    tracing::info!(collected, "collected {what}");
                }
            }
            Err(error) => {
                next_wait = failures.fail();
                tracing::warn!(%error, "{what} were not collected");
            }
        }
        service::Next::Continue
    })
}

/// The runtime collector is detached. Keep its destructive archive pass
/// inside the saved-state claim even if an ordinary daemon exit races it.
struct RecoveredArchiveCollection(Arc<Mutex<bool>>);

impl Drop for RecoveredArchiveCollection {
    fn drop(&mut self) {
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = false;
    }
}

/// Runs background storage collection until the daemon is gone.
fn start_runtime_collection(
    host: std::sync::Weak<state::HostLock>,
    root: std::path::PathBuf,
    recovered_archives: Option<Arc<Mutex<bool>>>,
    wake: Arc<wake::Wake>,
) -> io::Result<()> {
    let mut next_daily_collection = std::time::Instant::now();
    let mut next_run_expiry = next_daily_collection;
    let mut closed_session_attention = notifications::orphaned::Scan::default();
    let mut ended_actors = chat::retained_actor::EndedActorCollection::default();
    let mut model = None;
    runtime_collector(
        host,
        wake,
        DEFERRED_MAINTENANCE_DELAY,
        RUNTIME_COLLECT_INTERVAL,
        move |host, _| {
        if model.is_none() {
            let writer = host.services().workspace_registry();
            if let Some(writer) = writer {
                model = writer
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .execution_connection()
                    .inspect_err(|error| tracing::warn!(%error, "cannot open workspace maintenance connection"))
                    .ok();
            }
        }
        let now = std::time::Instant::now();
        if now >= next_daily_collection {
            next_daily_collection = now + DAILY_COLLECTION_INTERVAL;
            let serving = host
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .proof()
                .clone();
            match service::attempt("upgrade evidence collection", || {
                crate::upgrade::recovery::collect_superseded(&serving)
            }) {
                Ok(0) => {}
                Ok(files) => tracing::info!(files, "removed expired upgrade evidence"),
                Err(error) => tracing::warn!(%error, "upgrade evidence collection did not finish"),
            }
            if let Some(allowed) = recovered_archives
                .as_ref()
                .map(|gate| gate.lock().unwrap_or_else(|p| p.into_inner()))
                && *allowed
            {
                let store = host.upgrade_evidence();
                if let Some(store) = store
                    && let Err(error) = service::attempt("recovered conversation archive collection", || {
                        store.collect_recovered_archives()
                    })
                {
                    tracing::warn!(%error, "superseded conversation proof archives were not fully swept");
                }
            }
            if let Err(error) = service::attempt("account history staging cleanup", || {
                crate::account::handoff::sweep_interrupted().map_err(|error| error.to_string())
            }) {
                tracing::warn!(%error, "abandoned account history copies were not fully swept");
            }
        }
        // On its own deadline, so a pass before the model opens does not
        // put it off a day.
        if let Some(model) = &model
            && now >= next_run_expiry
        {
            next_run_expiry = now + DAILY_COLLECTION_INTERVAL;
            match service::attempt("closed agent run expiry", || {
                model.expire_closed_agent_runs(crate::chat::now_ms().unwrap_or(0))
            }) {
                Ok(0) => {}
                Ok(runs) => tracing::info!(runs, "forgot closed agents' runs past their retention"),
                Err(error) => tracing::warn!(%error, "closed agents' runs were not expired"),
            }
        }
        collect_runtime_directory(
            host,
            &root,
            model.as_ref(),
            &mut closed_session_attention,
            &mut ended_actors,
        )
    })
    .map(drop)
}

/// Runs `pass` with the host after `initial_delay` and then every `interval`
/// until `wake` stops or the host is gone. Only the first pass is told it is
/// first. A panicking pass is retried.
fn runtime_collector(
    host: std::sync::Weak<state::HostLock>,
    wake: Arc<wake::Wake>,
    initial_delay: Duration,
    interval: std::time::Duration,
    mut pass: impl FnMut(SharedHost, bool) + Send + 'static,
) -> io::Result<JoinHandle<()>> {
    let mut first = true;
    let mut next_wait = initial_delay;
    service::spawn("cagents-runtime-collect", interval, move || {
        if !wait_for_deferred_maintenance(&wake, next_wait) {
            return service::Next::Stop;
        }
        let Some(host) = host.upgrade() else {
            return service::Next::Stop;
        };
        // If `pass` panics, `service::spawn` already waits out its backoff
        // before calling this step again.
        next_wait = Duration::ZERO;
        pass(host, std::mem::replace(&mut first, false));
        next_wait = interval;
        service::Next::Continue
    })
}

/// One collection pass. Each chore is contained on its own, so one that keeps
/// panicking does not keep the others from running.
fn collect_runtime_directory(
    host: SharedHost,
    root: &std::path::Path,
    model: Option<&model::Registry>,
    closed_session_attention: &mut notifications::orphaned::Scan,
    ended_actors: &mut chat::retained_actor::EndedActorCollection,
) {
    collect_transcript_caches(root);
    match service::attempt("retired actor receipt compaction", || {
        chat::retained_actor::compact_retired_receipts(&host)
    }) {
        Ok(0) => {}
        Ok(bytes) => tracing::info!(bytes, "released retired actors' final transcripts"),
        Err(error) => tracing::warn!(%error, "retired actor receipts were not compacted"),
    }
    let proof = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .proof()
        .clone();
    if let Err(error) = service::attempt("final retained snapshot storage collection", || {
        crate::chat::runtime::collect_final_snapshot_storage(&proof)
    }) {
        tracing::warn!(%error, "final retained snapshot storage collection did not finish");
    }
    // Inventory reads use their own connection. Only final admission takes
    // the workspace writer and host locks.
    if let Some(model) = model {
        match service::attempt("closed-session notice collection", || {
            notifications::orphaned::collect(&host, model, closed_session_attention)
        }) {
            Ok(0) => {}
            Ok(notices) => tracing::debug!(notices, "acknowledged attention for closed sessions"),
            Err(error) => {
                tracing::debug!(%error, "closed-session attention inventory is incomplete")
            }
        }
        match service::attempt("ended actor collection", || {
            chat::retained_actor::collect_ended_actors(&host, model, ended_actors)
        }) {
            Ok(0) => {}
            Ok(rows) => tracing::info!(rows, "forgot ended actors no saved pane names"),
            Err(error) => tracing::warn!(%error, "ended actors were not collected"),
        }
        match service::attempt("worktree view compaction", || {
            model.compact_worktree_views()
        }) {
            Ok(Some((sequence, effects))) => {
                announce_compacted_views(&host, sequence, &effects);
                tracing::info!(
                    rows = effects.views.len(),
                    "compacted empty views of missing worktrees"
                );
            }
            Ok(None) => {}
            Err(error) => tracing::warn!(%error, "worktree view compaction did not finish"),
        }
    }
}

fn collect_transcript_caches(runtime_root: &std::path::Path) {
    // Also sweep the old layout. A previous daemon's live helper can still
    // own its tmpfs transcript and journal until it retires.
    for (storage, result) in [
        (
            "runtime",
            service::attempt("runtime chat cache cleanup", || {
                crate::transcript_cache::sweep(runtime_root).map_err(|error| error.to_string())
            }),
        ),
        (
            "disk",
            service::attempt("disk transcript cache cleanup", || {
                crate::transcript_cache::sweep_disk().map_err(|error| error.to_string())
            }),
        ),
    ] {
        match result {
            Ok(usage) if usage.count > 0 => tracing::info!(
                storage,
                caches = usage.count,
                bytes = usage.bytes,
                "reclaimed chat caches"
            ),
            Ok(_) => {}
            Err(error) => tracing::warn!(storage, %error, "chat cache cleanup was refused"),
        }
    }
}

fn announce_compacted_views(
    host: &SharedHost,
    sequence: u64,
    effects: &crate::workspace_model::delta::EditEffects,
) {
    host.announce_model_edit(
        agent_execution::EXECUTION_CLIENT,
        sequence,
        &crate::workspace_model::ModelEdit::AgentsChanged,
        effects,
    );
}

/// Reserve and configure the serving socket before restore can take ownership
/// of an original holder. The caller still holds HostLease and admission, and
/// does not publish readiness until restoration finishes. Only an ordinary
/// restore accepts clients meanwhile; see [`taking_up`].
fn listener_before_restore(
    paths: &RuntimePaths,
    reserved: Option<UnixListener>,
    restore: impl FnOnce(&UnixListener) -> Result<(), HostError>,
) -> Result<UnixListener, HostError> {
    let listener = match reserved {
        Some(listener) => listener,
        None => reserve_serving_listener(paths)?,
    };
    torture_fault::hit(torture_fault::STARTUP_AFTER_BIND_BEFORE_RESTORE);
    restore(&listener)?;
    Ok(listener)
}

fn reserve_serving_listener(paths: &RuntimePaths) -> io::Result<UnixListener> {
    let listener = crate::descriptor::bind(&paths.socket)?;
    fs::set_permissions(&paths.socket, fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

/// Runs `work` on this installation's shared-model store while holding the
/// daemon lease, so no daemon can open or convert the store meanwhile.
fn with_store_stopped<T>(work: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    let paths = RuntimePaths::discover().map_err(|error| error.to_string())?;
    let inherited =
        daemon::lease_handoff::clone_inherited_lease().map_err(|error| error.to_string())?;
    #[cfg(target_os = "macos")]
    let _publication = if inherited.is_none() {
        crate::install_guard::admit_darwin_state_access().map_err(|error| error.to_string())?
    } else {
        Some(
            crate::install_guard::admit_darwin_inherited_state_access()
                .map_err(|error| error.to_string())?,
        )
    };
    let _lease =
        HostLease::acquire_for_store_maintenance(&paths, inherited).map_err(
            |error| match error {
                PlatformError::AlreadyRunning { .. } => {
                    "a cagents daemon is running; stop it before reading or converting its store"
                        .to_owned()
                }
                error => error.to_string(),
            },
        )?;
    // A daemon in another runtime directory must not open the store while
    // this converts it. Released before the lease.
    let _state = crate::instance::state_claim::claim_store_maintenance(&paths.lock)
        .map_err(|error| error.to_string())?;
    work()
}

/// The schema of this installation's shared-model store, or `None` if there is
/// no store yet. The installer records it before a replacement daemon starts,
/// since that daemon may convert the store forward, so that a rollback can
/// convert it back without running the previous release.
pub fn stored_schema() -> Result<Option<u32>, String> {
    with_store_stopped(model::Registry::stored_schema)
}

/// Converts this installation's shared-model store back to schema `target`, so
/// a daemon that predates the current schema can open it after a rollback.
/// Refuses while a daemon runs. Returns the schema it converted from, or
/// `None` if there was nothing to do.
pub fn downgrade_store(target: u32) -> Result<Option<u32>, String> {
    with_store_stopped(|| {
        crate::upgrade::floor::preserve_for_downgrade().map_err(|error| {
            format!("Cannot protect captured chat history before downgrade: {error}")
        })?;
        crate::chat::native_holder::export_close_receipts_for_downgrade()?;
        crate::chat::runtime::export_final_snapshots_for_downgrade()?;
        model::Registry::downgrade(target)
    })
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) fn observe_fixture_startup(phase: &'static str, error: Option<&str>) {
    crate::fixture_startup::observe(phase, error);
}

/// Saves the conversation IDs and terminal resume hints an abandoned update's
/// checkpoint alone records, so the panes they name resume their conversations
/// rather than start new ones. The archive stays as evidence; a later start
/// finds nothing to save. An update that a reboot ended or a person abandoned
/// stays pending on disk until all it recorded is saved and what couldn't be is
/// reported, so a start that ends anywhere in between leaves the rest to the
/// next.
fn save_abandoned_identities(host: &SharedHost) {
    /// A way to a conversation that needs neither its card nor its ID.
    const RESUME_IT: &str =
        "choose Resume chat in the new tab (+) menu and look for it under its folder.";
    use crate::model::TerminalId;
    use crate::upgrade::handoff::{AbandonedArchive, UnattachedChat};
    use std::collections::BTreeSet;
    // A daemon without its shared model has nothing to save them to.
    let Ok(registry) = agent_execution::registry(host) else {
        return;
    };
    let store = match crate::upgrade::handoff::Store::existing() {
        Ok(Some(store)) => store,
        Ok(None) => return,
        Err(error) => {
            tracing::warn!(%error, "cannot read abandoned update evidence");
            return;
        }
    };
    let checkpoints = match store.abandoned_checkpoints() {
        Ok(checkpoints) => checkpoints,
        Err(error) => {
            tracing::warn!(%error, "cannot list abandoned update archives");
            return;
        }
    };
    // A conversation restore reattached is its holder's to name: that
    // reattachment saves the identity it confirmed, through the lineage it
    // authenticates. An adopted terminal likewise reports its own hint.
    let (restored, hosted, ended) = {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        (
            state.chats.keys().copied().collect::<BTreeSet<_>>(),
            state.terminals.keys().copied().collect::<BTreeSet<_>>(),
            state.update_ended_by_reboot.take(),
        )
    };
    let listeners = host.codex_listeners();
    // Latest last. This start's own is missing on disk if noting it failed.
    let set_aside = store.set_aside();
    let (mut pending, abandoned) = (set_aside.sources, set_aside.abandoned);
    if let Some(ended) = ended
        && !pending.contains(&ended)
    {
        pending.push(ended);
    }
    let (mut unread, mut undecodable) = (false, false);
    let mut checkpoints: Vec<_> = checkpoints
        .filter_map(|archive| match archive {
            Ok(AbandonedArchive::Read(checkpoint)) => Some(checkpoint),
            Ok(AbandonedArchive::Undecodable { name, error }) => {
                undecodable = true;
                tracing::warn!(archive = name, %error, "cannot understand an abandoned update's checkpoint");
                None
            }
            Err(error) => {
                unread = true;
                tracing::warn!(%error, "cannot read an abandoned update's checkpoint");
                None
            }
        })
        .collect();
    let missing: Vec<_> = pending
        .iter()
        .filter(|ended| {
            !checkpoints
                .iter()
                .any(|checkpoint| checkpoint.proof == **ended)
        })
        .cloned()
        .collect();
    if unread && !missing.is_empty() {
        // Its conversations could then learn an older update's IDs, which
        // nothing replaces later.
        tracing::warn!("cannot read an update set aside; the next start saves what it recorded");
        return;
    }
    // An archive fills only what a pane lacks, so the newest goes first: an
    // older update must not name a conversation the pane moved on from. One
    // that doesn't say when it was saved comes after all that do. The order in
    // which updates were set aside settles the rest.
    checkpoints.sort_by_key(|checkpoint| {
        let ended = pending.iter().position(|ended| *ended == checkpoint.proof);
        std::cmp::Reverse((checkpoint.saved_at_ms, ended))
    });
    // One whose archive is gone has nothing left to save.
    let mut unsaved = if undecodable { missing } else { Vec::new() };
    // What a newer archive couldn't save here, no older one may.
    let mut unsettled = BTreeSet::<TerminalId>::new();
    let mut hinted = BTreeSet::<TerminalId>::new();
    let mut settled = Vec::<TerminalId>::new();
    let mut lost: Vec<UnattachedChat> = Vec::new();
    for checkpoint in checkpoints {
        let just_ended = pending.contains(&checkpoint.proof);
        // Someone may have worked on after the update that they abandoned, so
        // its hints only fill in for missing ones.
        let by_reboot = just_ended && !abandoned.contains(&checkpoint.proof);
        let ending = if by_reboot {
            "This computer restarted during the update"
        } else {
            "The update was abandoned"
        };
        let mut failed = false;
        // Without a terminal's full lineage, fewer panes are known to be its.
        let checkpoint = match store.expand_terminal_history((*checkpoint).clone()) {
            Ok(expanded) => expanded,
            Err(error) => {
                failed = true;
                tracing::warn!(%error, "cannot read which terminals an abandoned update's came from");
                *checkpoint
            }
        };
        for (source, previous) in checkpoint
            .terminals
            .iter()
            .map(|terminal| (&terminal.source, &terminal.previous_sources))
            .chain(
                checkpoint
                    .carried
                    .iter()
                    .map(|terminal| (&terminal.source, &terminal.previous_sources)),
            )
            .filter(|(source, _)| !hosted.contains(&source.id))
        {
            if unsettled.contains(&source.id) {
                continue;
            }
            // Only the newest to name a terminal may replace its pane's hint.
            let newest = hinted.insert(source.id);
            let saved = registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .save_checkpoint_hint(source, previous, by_reboot && newest);
            match saved {
                Ok(true) => tracing::info!(terminal = %source.id,
                    "saved a resume hint only the abandoned update recorded"),
                Ok(false) => {}
                Err(error) => {
                    failed = true;
                    unsettled.insert(source.id);
                    tracing::warn!(terminal = %source.id, %error,
                        "cannot save the abandoned update's resume hint for this terminal");
                }
            }
        }
        let unheld: Vec<_> = checkpoint
            .chats
            .into_iter()
            .filter(|chat| {
                !restored.contains(&chat.source.id) && !unsettled.contains(&chat.source.id)
            })
            .collect();
        let saved = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .save_checkpoint_identities(&unheld, &listeners);
        if !saved.written.is_empty() {
            tracing::info!(chats = ?saved.written, "saved conversation IDs only the abandoned update recorded");
            // An earlier start may have reported that it couldn't.
            if just_ended {
                settled.extend(&saved.written);
            }
        }
        failed |= !saved.failed.is_empty();
        unsettled.extend(saved.failed.iter().map(|(chat, _)| *chat));
        // A person learns once of an ID this update cost its card. Older
        // archives are read at every start, long after they were acted on.
        let mut tell = |chat: TerminalId, reason: String| {
            if just_ended
                && !lost.iter().any(|told| told.summary.id == chat)
                && let Some(entry) = unheld.iter().find(|entry| entry.source.id == chat)
            {
                lost.push(UnattachedChat::stopped(entry.clone(), reason));
            }
        };
        for chat in saved.unrecoverable {
            let conversation = unheld
                .iter()
                .find(|entry| entry.source.id == chat)
                .and_then(|entry| entry.launch.session_id.as_deref());
            tell(
                chat,
                format!(
                    "{ending}, and this chat's card has since moved on to another conversation. To open this one again, {RESUME_IT}"
                ),
            );
            tracing::warn!(
                %chat,
                conversation,
                "the chat's pane or agent now shows another process; resume its conversation manually"
            );
        }
        for (chat, error) in saved.failed {
            tracing::warn!(%chat, %error, "cannot save the abandoned update's ID for this chat; a later start tries again unless it is reopened first");
            tell(
                chat,
                format!(
                    "{ending}, and the conversation's ID could not be saved to its card: {error}. If its card opens without it, {RESUME_IT}"
                ),
            );
        }
        if failed && just_ended {
            unsaved.push(checkpoint.proof);
        }
    }
    if let Err(error) = store.record_unattached(&lost, &settled) {
        tracing::warn!(%error, "cannot report the chats whose conversation IDs were not saved");
        return;
    }
    pending.retain(|ended| !unsaved.contains(ended));
    if let Err(error) = store.forget_set_aside(&pending) {
        tracing::warn!(%error, "cannot note that an update set aside is settled; the next start checks it again");
    }
}

/// Saves each open agent's conversation ID to its pane where the pane shows
/// the same process without one, so a chat whose process is gone reopens its
/// conversation instead of reporting that cagents lost track of it.
fn save_agent_pane_identities(host: &SharedHost) {
    let Ok(registry) = agent_execution::registry(host) else {
        return;
    };
    let saved = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .save_agent_pane_identities();
    if let Some(error) = saved.unread {
        tracing::warn!(%error, "cannot read the agents whose panes lack their conversation ID");
    }
    if !saved.written.is_empty() {
        tracing::info!(chats = ?saved.written, "saved agents' conversation IDs to the panes that lacked them");
    }
    for (chat, error) in saved.failed {
        tracing::warn!(%chat, %error, "cannot save this agent's conversation ID to its pane; a later start tries again");
    }
}

fn open_chat_deliveries(
    require_durable_workspace: bool,
) -> io::Result<(Option<Arc<crate::chat::runtime::Deliveries>>, bool)> {
    use crate::chat::runtime::Deliveries;

    let path = || {
        crate::instance::project_dirs()
            .map(|directories| directories.data_dir().join(Deliveries::FILE_NAME))
            .ok_or_else(|| "the data directory is unavailable".to_owned())
    };
    match path().and_then(|path| Deliveries::open(&path, damaged::open_or_copy)) {
        Ok(deliveries) => return Ok((Some(Arc::new(deliveries)), true)),
        Err(error) if require_durable_workspace => {
            return Err(io::Error::other(format!(
                "Cannot reopen the message delivery ledger: {error}"
            )));
        }
        Err(error) => {
            tracing::warn!(%error, "cannot open the message delivery ledger; using memory")
        }
    }
    let deliveries = match Deliveries::in_memory() {
        Ok(deliveries) => Arc::new(deliveries),
        Err(error) => {
            tracing::error!(%error, "cannot open an in-memory message delivery ledger");
            return Ok((None, false));
        }
    };
    let fallback = Arc::downgrade(&deliveries);
    let interval = std::time::Duration::from_secs(1);
    let mut backoff = service::Backoff::new(interval);
    let mut wait = backoff.fail();
    if let Err(error) = service::spawn("cagents-chat-deliveries", interval, move || {
        thread::sleep(wait);
        let Some(deliveries) = fallback.upgrade() else {
            return service::Next::Stop;
        };
        match path().and_then(|path| deliveries.restore_persistence(&path, damaged::open_or_copy)) {
            Ok(()) => {
                tracing::info!("the persistent message delivery ledger is available again");
                service::Next::Stop
            }
            Err(error) => {
                wait = backoff.fail();
                tracing::warn!(%error, retry_seconds = wait.as_secs(),
                               "the message delivery ledger is still unavailable; using memory");
                service::Next::Continue
            }
        }
    }) {
        tracing::error!(%error, "cannot schedule reopening the message delivery ledger");
    }
    Ok((Some(deliveries), false))
}

#[cfg(target_os = "linux")]
mod workspace_reopen;

/// Reads all of the service's databases once, when the start's own work is
/// done: a fault of the disk can lie for long where nothing reads.
fn look_for_damage() {
    let looked = std::thread::Builder::new()
        .name("cagents-damage-check".into())
        .spawn(|| {
            std::thread::sleep(Duration::from_secs(60));
            if let Err(error) = model::Registry::look_for_damage() {
                tracing::warn!(%error, "the workspace registry could not be checked for damage");
            }
            let Some(directories) = crate::instance::project_dirs() else {
                return;
            };
            for store in [
                schedules::FILE_NAME,
                unfinished::FILE_NAME,
                work::FILE_NAME,
                notifications::FILE_NAME,
                crate::chat::runtime::Deliveries::FILE_NAME,
            ] {
                if let Err(error) = damaged::look(&directories.data_dir().join(store)) {
                    tracing::warn!(%error, store, "a database could not be checked for damage");
                }
            }
        });
    if let Err(error) = looked {
        tracing::warn!(%error, "the service's databases are not checked for damage");
    }
}

fn workspace_reopening(_host: &SharedHost) -> bool {
    #[cfg(target_os = "linux")]
    {
        _host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .workspace_reopening
    }
    #[cfg(not(target_os = "linux"))]
    false
}

/// What a start does about a saved workspace that it can't open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UnopenedWorkspace {
    /// It repairs a damaged one, and otherwise serves without it.
    Repaired,
    /// It serves without it, and leaves it to the version that comes back.
    Left,
    /// It fails.
    Refused,
}

/// Prepare the registry and its independent writers before publishing any of
/// them. Linux updates need usable writers. Darwin also validates the effects
/// of the strict workspace initialization used by its cutover.
fn open_workspace(
    require_durable_workspace: bool,
    managed_candidate: bool,
    unopened: UnopenedWorkspace,
) -> io::Result<(state::WorkspaceConnections, bool)> {
    // An update or its way back needs the registry as it was left.
    let opened = if require_durable_workspace
        || managed_candidate
        || unopened != UnopenedWorkspace::Repaired
    {
        model::Registry::open()
    } else {
        model::Registry::open_or_repair()
    };
    let mut registry = opened.map_err(|error| {
        io::Error::other(format!("Cannot reopen the shared workspace model: {error}"))
    })?;
    steps::done("registry");
    match crate::agent_execution::concurrency::Setting::configured() {
        Ok(setting) => registry.use_concurrency(setting),
        Err(error) => tracing::warn!(
            %error,
            "the agent concurrency limit cannot be configured; the default applies"
        ),
    }
    prepare_workspace(
        registry,
        require_durable_workspace,
        managed_candidate || unopened == UnopenedWorkspace::Refused,
    )
}

/// Does a start's own work in `registry` and opens its writers.
fn prepare_workspace(
    mut registry: model::Registry,
    require_durable_workspace: bool,
    managed_candidate: bool,
) -> io::Result<(state::WorkspaceConnections, bool)> {
    // A failed best-effort repair leaves the old strips readable. Only the
    // strict Darwin cutover requires this repair as part of its publication.
    let repaired = match registry.adopt_worktree_views() {
        Ok(adopted) => {
            if adopted.strips > 0 {
                tracing::info!(
                    strips = adopted.strips,
                    panes = adopted.panes,
                    channels = adopted.created_channels,
                    kept = adopted.kept,
                    failed = adopted.failed,
                    "moved worktree strips into their checkouts' channels"
                );
            }
            adopted.failed == 0
        }
        Err(error) if require_durable_workspace => {
            return Err(io::Error::other(format!(
                "Cannot reopen saved workspace views: {error}"
            )));
        }
        Err(error) => {
            tracing::error!(%error, "worktree strips were not moved into their checkouts; they still open as strips");
            false
        }
    };
    steps::done("worktree views");
    // Best effort: a title left behind goes at the next start or page load.
    if let Err(error) = registry.forget_page_titles() {
        tracing::warn!(%error, "saved page titles were not cleared");
    }
    steps::done("page titles");
    let workspace = state::WorkspaceConnections::open(registry);
    steps::done("writers");
    let durable = repaired && workspace.durable();
    if (require_durable_workspace && !durable)
        || (managed_candidate && !workspace.writers_available())
    {
        return Err(io::Error::other(
            "Cannot reopen every required workspace writer",
        ));
    }
    Ok((workspace, durable))
}

#[cfg(target_os = "linux")]
fn adopt_workspace_after_reopen(
    host: &SharedHost,
    mut workspace: state::WorkspaceConnections,
    cancelled: &std::sync::atomic::AtomicBool,
) -> bool {
    let stopping = || cancelled.load(Ordering::Acquire) || daemon::termination_requested();
    if stopping() {
        return true;
    }
    let control_gate = Arc::clone(host.control_gate());
    let Some(admission) = control_gate.try_shared() else {
        return false;
    };
    let recover_model_effects = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state.is_shutting_down() {
            return true;
        }
        state.startup_recovery().is_none()
    };
    // Do the startup model work that needed a writer before admitting new
    // durable work. Existing terminal and chat I/O uses its own custody.
    if recover_model_effects
        && let Some(writer) = workspace.execution_writer()
        && let Err(error) = update_recovery::settle_reopened_model(host, writer)
    {
        tracing::warn!(%error, "cannot reconcile previous workspace runs");
    }
    {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        if stopping() || state.is_shutting_down() {
            return true;
        }
        state.install_workspace(workspace);
        state.workspace_reopening = false;
    }
    drop(admission);
    workspace::titles::install(host);
    workspace::terminal_metadata::install(host);
    tracing::info!("the shared workspace and its writers are available again");
    daemon::wake();
    if recover_model_effects && !stopping() {
        if let Err(error) = model::floor::restore_presentations(None) {
            tracing::warn!(%error, "cannot restore deferred update presentations");
        }
        if let Err(error) = chat::retained_actor::reconcile_startup_losses(host) {
            tracing::warn!(%error, "cannot reconcile deferred retained actor outcomes");
        }
        if let Err(error) = model::floor::restore_rollback_history(host) {
            tracing::warn!(%error, "cannot restore protected chat history after reopening the workspace");
        }
        save_abandoned_identities(host);
        workspace::adopt_foreign_panes(host);
        chat::adopt_resumed_panes(host);
        save_agent_pane_identities(host);
    }
    true
}

/// Initialize the serving daemon under its runtime and saved-data leases.
/// The returned services stay owned by the daemon until its main loop exits.
fn initialize_serving_host(
    host: &SharedHost,
    paths: &RuntimePaths,
    first_this_boot: bool,
    require_durable_workspace: bool,
    managed_candidate: bool,
    unopened: UnopenedWorkspace,
    notification_application: crate::notifications::Application,
) -> Result<
    (
        Option<notifications::Broker>,
        activity::Monitor,
        Option<unfinished::Writer>,
        bool,
    ),
    HostError,
> {
    // Before anything is launched, so the epoch precedes every launch.
    let proof = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .proof_handle();
    crate::lineage_birth::open_instance_epoch(&proof.boot_id, first_this_boot);
    daemon::settle_boot_epoch(&paths.directory);
    // Before anything is launched or adopted: sessions launched through this
    // entry by an earlier daemon now run the CLI that speaks this protocol.
    if let Err(error) = crate::agent_execution::bundled::publish_serving_cli(&paths.directory) {
        tracing::warn!(
            %error,
            "sessions will name this version's CLI directory, which a later update does not follow"
        );
    }
    #[cfg(target_os = "macos")]
    {
        // Capture the login shell's PATH before admitting native provider
        // launches. The bounded shell probe imports only PATH and is cached.
        // LaunchServices and launchd can both start with a shorter PATH.
        if let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            let _ = runtime.block_on(crate::account::probe::search_path());
        }
    }
    steps::done("bundled CLI");
    let codex_listeners = chat::CodexListenerRoots::in_runtime_directory(&paths.directory);
    let native_chat_capacity = crate::native_chat_capacity::load_or_default() as usize;
    let (chat_deliveries, durable_deliveries) = open_chat_deliveries(require_durable_workspace)?;
    steps::done("message ledger");
    let prompt_cache = Arc::new(agent_execution::prompt_cache::Calibration::installation());
    host.services().set_chat_deliveries(chat_deliveries);
    host.services().set_prompt_cache(prompt_cache);
    host.set_codex_listeners(codex_listeners);
    {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        state.native_chat_capacity = native_chat_capacity;
        state.enable_holder_recovery();
        state.recovery_socket = Some(paths.socket.clone());
    }
    // A daemon that cannot open the shared-model store still hosts terminals.
    // The model is reported unavailable to the clients that ask for it, which is
    // what keeps a window from mistaking a broken store for an empty registry
    // and donating its state over and over.
    #[cfg(all(test, target_os = "linux"))]
    observe_fixture_startup("opening workspace model", None);
    steps::done("settings");
    let opened = open_workspace(require_durable_workspace, managed_candidate, unopened);
    let durable_model = match opened {
        Ok((workspace, durable)) => {
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            state.install_workspace(workspace);
            #[cfg(target_os = "linux")]
            {
                state.workspace_reopening = false;
            }
            durable
        }
        Err(error) if require_durable_workspace || unopened == UnopenedWorkspace::Refused => {
            return Err(error.into());
        }
        Err(error) => {
            tracing::error!(%error, "the shared workspace is unavailable; the daemon can still host sessions");
            false
        }
    };
    workspace::titles::install(host);
    workspace::terminal_metadata::install(host);
    #[cfg(all(test, target_os = "linux"))]
    observe_fixture_startup("workspace model opened", None);
    steps::done("titles");
    let notification_broker = match notifications::Broker::start(host, notification_application) {
        Ok(broker) => Some(broker),
        Err(error) => {
            tracing::warn!(%error, "agent notifications are unavailable");
            None
        }
    };
    if let Some(broker) = &notification_broker {
        host.services().set_mobile_relay(broker.mobile_relay());
        host.services().set_notifications(Some(broker.handle()));
    }
    steps::done("notifications");
    // Before any chat is restored, which it learns from.
    let chat_record = match unfinished::Handle::open() {
        Ok((handle, writer)) => {
            host.services().set_unfinished(Some(handle));
            Some(writer)
        }
        Err(error) => {
            tracing::warn!(%error, "agents that were cut off cannot be marked");
            None
        }
    };
    steps::done("unfinished chats");
    // Before any chat is restored, as one may have more to flush.
    match chat::transcript_flush::start() {
        Ok(handle) => host.services().set_transcript_flush(Some(handle)),
        Err(error) => {
            tracing::warn!(%error, "what agents write is left to the kernel to write out");
        }
    }
    if let Err(error) = crate::terminal::sweep_stale_report_sockets(&paths.directory) {
        tracing::warn!(%error, "stale terminal report sockets could not be swept");
    }
    look_for_damage();
    steps::done("caches");
    // Git may take long over it on a slow disk.
    let creations = host.services().worktree_creations();
    let recovering = std::thread::Builder::new()
        .name("cagents-worktree-creations".into())
        .spawn(move || creations.recover());
    if let Err(error) = recovering {
        tracing::warn!(%error, "interrupted worktree creations are settled when a window asks");
    }
    // This mandatory thread service must be available before any adoption
    // can discard the holder's replay copy. It observes no process until the
    // same HostState publishes one; it initiates no execution.
    #[cfg(all(test, target_os = "linux"))]
    observe_fixture_startup("starting activity monitor", None);
    let agent_activity = activity::Monitor::start(host)?;
    #[cfg(all(test, target_os = "linux"))]
    observe_fixture_startup("activity monitor started", None);
    steps::done("activity monitor");
    Ok((
        notification_broker,
        agent_activity,
        chat_record,
        durable_deliveries && durable_model,
    ))
}

pub fn run(mut admission: DaemonAdmission) -> Result<(), HostError> {
    #[cfg(all(test, target_os = "linux"))]
    observe_fixture_startup("host run entered", None);
    steps::begin();
    let executable = crate::process::current_executable()?;
    let editor_requested =
        std::env::args_os().any(|arg| arg == crate::instance::CEDITOR_NOTIFICATION_ARGUMENT);
    // Admission holds the launch fence through startup. A supervised trial or
    // rollback was already handed over ahead of `current`.
    if editor_requested && admission.supervision.successor().is_none() {
        crate::instance::validate_editor_daemon_version(&executable)?;
    }
    let notification_application =
        crate::instance::notification_daemon_application(&executable, editor_requested)?;
    daemon::install_signal_handlers()?;
    crate::descriptor_limit::raise();
    // Holders start from this image; pin it before an update replaces the
    // installed daemon.
    if let Err(error) = crate::process::pin_own_image() {
        tracing::warn!(%error, "terminal and chat holders cannot be started");
    }
    let paths = RuntimePaths::discover()?;
    let retirement_owned_by_updater = admission.retirement_owned_by_updater;
    #[cfg(all(test, target_os = "linux"))]
    let fixture_user = admission.fixture_user.take();
    #[cfg(test)]
    let provider_scheduler_enabled = admission.fixture_provider_scheduler;
    #[cfg(not(test))]
    let provider_scheduler_enabled = true;
    let mut standby = admission.standby.take();
    let supervision = std::mem::take(&mut admission.supervision);
    #[cfg(target_os = "macos")]
    let mut ready_admission = standby
        .as_mut()
        .and_then(daemon::standby::Activated::take_ready_admission);
    #[cfg(target_os = "macos")]
    if ready_admission.is_none() {
        crate::update::admit_darwin_saved_state(&crate::process::current_executable()?)
            .map_err(io::Error::other)?;
    }
    #[cfg(target_os = "macos")]
    let proof = match &ready_admission {
        Some(ready) => ready.successor().clone(),
        None => daemon::new_host_session_proof()?,
    };
    #[cfg(not(target_os = "macos"))]
    let proof = daemon::new_host_session_proof()?;
    let acquire_runtime = |inherited| {
        #[cfg(target_os = "macos")]
        if let Some(ready) = &ready_admission {
            return ready.acquire_runtime(&paths, inherited);
        }
        HostLease::acquire_with_handoff(&paths, &proof, inherited)
    };
    #[cfg(target_os = "linux")]
    let inherited_update = admission.lease.is_some() && admission._guard.inherited_launch_fence();
    #[cfg(target_os = "linux")]
    let managed_candidate = standby.is_some()
        || inherited_update
        || (admission._guard.inherited_launch_fence()
            && admission
                .workspace_candidate
                .as_ref()
                .is_some_and(|path| path.canonicalize().is_ok_and(|path| path == executable)));
    steps::done("process");
    let lease = match supervision.successor() {
        Some(place) => place.acquire(&paths, &proof)?,
        None => acquire_runtime(admission.lease.take())?,
    };
    let first_this_boot = lease.first_this_boot();
    steps::done("lease");
    // The lease excludes daemons only in this runtime directory. Before this
    // daemon restores, publishes or saves anything, it also claims the saved
    // data, which a daemon in another runtime directory may already serve.
    // Declared after the lease, it is released first. Darwin's installer
    // checks the production claim before changing or removing any saved data.
    let claim_state = || {
        crate::instance::state_claim::claim_daemon_state(
            &paths.lock,
            proof.host_session_id.as_str(),
        )
    };
    #[cfg(target_os = "macos")]
    let state = ready_admission
        .as_ref()
        .map_or_else(claim_state, |ready| ready.claim_saved_state(&paths.lock));
    #[cfg(not(target_os = "macos"))]
    let state = claim_state();
    let saved_state_claim = match state {
        Ok(claim) => Some(claim),
        Err(error) => match crate::instance::state_claim::state_in_use(&error) {
            Some(refusal) => return Err(HostError::StateInUse(refusal.clone())),
            #[cfg(target_os = "linux")]
            None if managed_candidate => return Err(error.into()),
            #[cfg(target_os = "macos")]
            None if ready_admission.is_some()
                || !crate::instance::IS_DEVELOPMENT
                || crate::update::runs_from_installation() =>
            {
                return Err(error.into());
            }
            None => {
                tracing::warn!(%error, "could not claim this instance's saved data; a daemon in another runtime directory is not kept away from it");
                None
            }
        },
    };
    steps::done("claim");
    // Before anything is adopted or written. Without its projects and agents
    // cagents would look emptied, where the release that saved them has them.
    match model::Registry::newer_schema() {
        Ok(None) => {}
        Ok(Some(schema)) => return Err(HostError::NewerStore(schema)),
        // Opening it says why, and repairs it where that helps.
        Err(error) => {
            tracing::warn!(%error, "could not read which releases can use the workspace store")
        }
    }
    // Drop before saved_state_claim so a successor cannot publish into the
    // shared directory while this daemon is still reclaiming it.
    let recovered_archives = saved_state_claim
        .is_some()
        .then(|| RecoveredArchiveCollection(Arc::new(Mutex::new(true))));
    #[cfg(all(test, target_os = "linux"))]
    observe_fixture_startup("daemon lease acquired", None);
    steps::done("schema");
    #[cfg(target_os = "linux")]
    let accepted_ready = if inherited_update {
        match crate::update::accept_linux_update_handoff(&proof) {
            Ok(ready) => ready,
            Err(error) => {
                tracing::warn!(%error, "could not accept completion of the interrupted update");
                None
            }
        }
    } else {
        None
    };
    // A close outcome belongs to the saved window even across a daemon
    // restart. Only the daemon that holds the saved-state claim may write it.
    let receipt_root = saved_state_claim
        .as_ref()
        .and_then(|_| crate::instance::project_dirs())
        .map_or_else(
            || paths.directory.clone(),
            |dirs| dirs.data_dir().to_path_buf(),
        );
    #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
    let mut state = HostState::new(crate::model::DaemonRun {
        proof,
        turn: lease.turn(),
    });
    if saved_state_claim.is_some() {
        // Only other computers need the ID, and they refuse a daemon that
        // reports none. Everything on this one opens without it.
        match crate::device::load_or_create_id(&receipt_root) {
            Ok(id) => state.device_id.set(Some(id)),
            Err(error) => tracing::error!(
                %error,
                "this computer's device ID cannot be read; computers that saved it cannot connect until the next start that can read it"
            ),
        }
    }
    state
        .exited_queue_archive
        .replace(Arc::new(chat::queue_transfer::Archive::new(
            &paths.directory,
            state.proof().boot_id.clone(),
        )));
    #[cfg(not(target_os = "linux"))]
    let managed_candidate = false;
    #[cfg(target_os = "linux")]
    {
        state.workspace_reopening = managed_candidate;
    }
    let (close_journal, _close_write_retry) = chat::background_close::Journal::start(
        receipt_root.join("chat-close-receipts"),
        Arc::clone(&state.control_gate),
    );
    state
        .services
        .set_background_chat_closes(Some(close_journal));
    if let Err(error) = crate::terminal::recover_orphaned_freezes_in_runtime(
        &paths.directory,
        &state.proof().boot_id,
    ) {
        tracing::warn!(%error, "could not recover orphaned terminal freezes");
    }
    let host: SharedHost = Arc::new(crate::host::state::HostLock::new(state));
    #[cfg(target_os = "macos")]
    let mut local_publication = standby
        .as_mut()
        .and_then(daemon::standby::Activated::take_local_publication);
    let reserved_listener = match supervision.successor() {
        Some(place) => Some(place.listener(&paths, || reserve_serving_listener(&paths))?),
        // Inherited Ready custody must reserve its listener before selecting a
        // staged build or claiming permission to change the workspace.
        #[cfg(target_os = "macos")]
        None if ready_admission.is_some() => Some(reserve_serving_listener(&paths)?),
        None => None,
    };
    #[cfg(target_os = "macos")]
    let mut parked_installed = if let Some(ready) = &ready_admission
        && local_publication.is_some()
        && let Some(parked) =
            update_recovery::park_installed_ready(&host, ready).map_err(io::Error::other)?
    {
        select_parked_terminals(
            &host,
            ready,
            local_publication.take().unwrap(),
            &parked.checkpoint,
        )
        .map_err(io::Error::other)?;
        host.lifecycle().set_publishing_startup(true);
        Some(parked)
    } else {
        None
    };
    #[cfg(target_os = "macos")]
    if standby.is_none()
        && let Err(error) = crate::update::retire_completed_cutover_checkpoint()
    {
        tracing::warn!(%error, "could not retire the selected daemon's verified checkpoint");
    }
    // Before anything reads the checkpoint to replay, park or settle it.
    #[cfg_attr(not(target_os = "macos"), allow(unused_variables))]
    let ended_by_reboot =
        update_recovery::set_aside_ended_by_reboot(&host, saved_state_claim.as_ref())?;
    #[cfg(target_os = "macos")]
    let mut cutover_checkpoint = Some(if parked_installed.is_some() || ended_by_reboot {
        crate::update::CutoverStartupCheckpoint::Unsettled
    } else {
        crate::update::cutover_startup_checkpoint().map_err(io::Error::other)?
    });
    #[cfg(target_os = "macos")]
    if let Some(crate::update::CutoverStartupCheckpoint::ParkedReady { digest, .. }) =
        &cutover_checkpoint
    {
        let parked = update_recovery::park_carried_ready(&host, digest)
            .map_err(io::Error::other)?
            .ok_or_else(|| {
                io::Error::other("The selected checkpoint lost its exact terminal roster")
            })?;
        host.lifecycle().set_publishing_startup(true);
        parked_installed = Some(parked);
    }
    #[cfg(target_os = "macos")]
    let require_durable_workspace = match &ready_admission {
        Some(ready) => {
            ready.begin_workspace_effects()?;
            ready.begin_workspace_initialization()?;
            ready.requires_durable_workspace() || parked_installed.is_some()
        }
        None => matches!(
            cutover_checkpoint,
            Some(crate::update::CutoverStartupCheckpoint::ParkedReady { .. })
        ),
    };
    #[cfg(not(target_os = "macos"))]
    let require_durable_workspace = false;
    // The version this one replaces comes back if this one can't open the
    // saved workspace, which is better than running without it. On trial it
    // says so once it serves, since the other may not be able to either.
    let unopened = if supervision
        .successor()
        .is_some_and(supervisor::Successor::on_trial)
    {
        UnopenedWorkspace::Left
    } else {
        UnopenedWorkspace::Repaired
    };
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let unopened = if standby
        .as_ref()
        .is_some_and(|standby| standby.ended().is_some())
    {
        UnopenedWorkspace::Refused
    } else {
        unopened
    };
    steps::done("own records");
    let next_client_id = Arc::new(AtomicU64::new(1));
    let client_capacity = Arc::new(ClientCapacity::new(MAX_ACTIVE_CLIENTS));
    // Who started this daemon to take over from another waits until it has
    // everything, and until then takes any answer for one that it does.
    let serves_first = standby.is_none() && !managed_candidate;
    #[cfg(target_os = "macos")]
    let serves_first = serves_first
        && ready_admission.is_none()
        && parked_installed.is_none()
        && cutover_checkpoint
            .as_ref()
            .is_none_or(|entry| entry.saved_digest().is_none());
    let let_in = |listener: &UnixListener| {
        host.lifecycle().taking_up().begin();
        let reception = Reception::open(
            &host,
            listener,
            &next_client_id,
            &client_capacity,
            #[cfg(all(test, target_os = "linux"))]
            fixture_user.clone(),
        )
        .inspect_err(|error| {
            tracing::warn!(%error, "clients are let in once the start has finished");
        })
        .ok();
        if reception.is_some() {
            steps::answering();
        }
        reception
    };
    // From when it answers clients, another is started should it end, and
    // another version can take its place.
    let supervise = |supervision: Supervision, listener: &UnixListener| {
        let arguments = if editor_requested {
            vec![crate::instance::CEDITOR_NOTIFICATION_ARGUMENT.to_owned()]
        } else {
            Vec::new()
        };
        let line = host.services().supervisor();
        let expected_before = kept::expected_before();
        let expected = supervision
            .successor()
            .and_then(supervisor::Successor::expects);
        let supervised = supervision.serve(
            listener,
            &lease,
            supervisor::Duties {
                arguments,
                line: Arc::clone(&line),
                part: Box::new({
                    let host = Arc::clone(&host);
                    move || parting::let_go(&host)
                }),
                kept: Box::new({
                    let line = Arc::clone(&line);
                    move || kept::stays(&line, expected_before.clone())
                }),
            },
        );
        if let Some(expected) = expected
            && let Err(error) = parting::watch_health(&host, expected, line)
        {
            // During a trial the supervisor hears nothing, and has the version
            // from before back.
            tracing::error!(%error, "nobody sees whether everything goes on in this daemon");
        }
        supervised
    };
    let from_supervisor = supervision.successor().is_some();
    let replaced_current = admission.replaced_current.take();
    let mut supervision = Some(supervision);
    let mut supervised = None;
    // Who serves and how far the start has come needs nothing from the saved
    // workspace. An update's checkpoint says first which way its sessions come
    // back, and not each of them has clients let in before the end.
    let mut reception = None;
    let reserved_listener =
        if serves_first && !crate::upgrade::handoff::Store::may_hold_checkpoint() {
            let listener = match reserved_listener {
                Some(listener) => listener,
                None => reserve_serving_listener(&paths)?,
            };
            reception = let_in(&listener);
            if reception.is_some() {
                supervised = supervision
                    .take()
                    .and_then(|supervision| supervise(supervision, &listener));
            }
            steps::done("listener");
            Some(listener)
        } else {
            reserved_listener
        };
    // Only the daemon that holds the saved state knows what the person allowed.
    // Opened after Reception so the first answer doesn't wait on it, and before
    // any request needing Everything or parked-terminal activation can run.
    if saved_state_claim.is_some() {
        host.phone_access().open(
            receipt_root.join(phone_access::FILE),
            crate::mobile::pairing::AuthorizedKeys::of_user(),
        );
    }
    steps::done("phone access");
    let initialized = initialize_serving_host(
        &host,
        &paths,
        first_this_boot,
        require_durable_workspace,
        managed_candidate,
        unopened,
        notification_application,
    );
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let (Err(error), Some(standby)) = (&initialized, &standby) {
        standby.failed(error);
    }
    // Dropping the chat record's writer waits for its last change.
    let (_notification_broker, _agent_activity, _chat_record, _durable_workspace) = initialized?;
    #[cfg(target_os = "linux")]
    let mut workspace_retry = if workspace_reopening(&host) {
        // Allocate the worker before adopting owners. It does not open or
        // publish a model until synchronous restoration is complete.
        Some(workspace_reopen::Retry::new(&host)?)
    } else {
        None
    };
    #[cfg(target_os = "linux")]
    let mut start_reopened_services = workspace_retry.is_some();
    #[cfg(target_os = "macos")]
    if _durable_workspace && let Some(ready) = &ready_admission {
        ready.finish_workspace_initialization()?;
    }
    // A Ready candidate must first record its workspace effects. Before
    // that fence the updater may return to a source that reads flat receipts.
    let receipt_proof = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .proof()
        .clone();
    if let Err(error) = crate::chat::native_holder::maintain_close_receipts(&receipt_proof) {
        tracing::warn!(%error, "could not compact native close receipts");
    }
    steps::done("close receipts");
    if saved_state_claim.is_some()
        && let Err(error) = model::floor::restore_rollback_history(&host)
    {
        tracing::warn!(%error, "Cannot restore protected chat history after downgrade");
    }
    steps::done("downgraded history");
    // Read while the update's own record is there, before a conversation it
    // interrupted opens again and shows who stopped it.
    if saved_state_claim.is_some()
        && let Err(error) = crate::stopped_turns::keep()
    {
        tracing::warn!(%error, "could not keep which turns the update stopped");
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let Some(ended) = standby.as_ref().and_then(daemon::standby::Activated::ended)
        && let Err(error) = update_recovery::continue_ended(&host, ended)
    {
        tracing::warn!(%error, "agents the update cut off do not go on by themselves");
    }
    steps::done("stopped turns");
    let mut recovered_prepared = false;
    #[cfg(target_os = "macos")]
    let mut installed_restoration = None;
    let listener = listener_before_restore(&paths, reserved_listener, |listener| {
        #[cfg(target_os = "macos")]
        if parked_installed.is_some() {
            return Ok(());
        }
        #[cfg(all(test, target_os = "linux"))]
        observe_fixture_startup("restore inherited recovery", None);
        let restored = (|| -> io::Result<()> {
            #[cfg(target_os = "macos")]
            if let Some(admission) = ready_admission.take() {
                admission.begin_workspace_restore()?;
                let restored = update_recovery::restore_installed_ready(&host, &admission)
                    .map_err(io::Error::other)?;
                installed_restoration = Some(InstalledRestoration::Ready {
                    admission,
                    restored,
                });
                return Ok(());
            }
            if let Some(_record) = update_recovery::restore(&host).map_err(io::Error::other)? {
                recovered_prepared = true;
                #[cfg(target_os = "macos")]
                {
                    installed_restoration = Some(InstalledRestoration::Prepared(_record));
                }
                return Ok(());
            }
            #[cfg(all(test, target_os = "linux"))]
            observe_fixture_startup("restore settled Prepared", None);
            if update_recovery::restore_settled(&host).map_err(io::Error::other)? {
                recovered_prepared = true;
                return Ok(());
            }
            #[cfg(all(test, target_os = "linux"))]
            observe_fixture_startup("restore ordinary", None);
            if serves_first && reception.is_none() {
                reception = let_in(listener);
                if reception.is_some() {
                    supervised = supervision
                        .take()
                        .and_then(|supervision| supervise(supervision, listener));
                }
            }
            #[cfg(target_os = "macos")]
            let ordinary = cutover_checkpoint
                .as_ref()
                .and_then(|entry| entry.saved_digest())
                .map_or_else(
                    || update_recovery::restore_ordinary(&host),
                    |digest| update_recovery::restore_observed_adoption(&host, digest),
                );
            #[cfg(target_os = "linux")]
            let ordinary = accepted_ready.as_deref().map_or_else(
                || update_recovery::restore_ordinary(&host),
                |digest| update_recovery::restore_observed_adoption(&host, digest),
            );
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            let ordinary = update_recovery::restore_ordinary(&host);
            ordinary.map_err(io::Error::other)?;
            #[cfg(target_os = "macos")]
            if matches!(
                cutover_checkpoint.as_ref(),
                Some(crate::update::CutoverStartupCheckpoint::Absent)
            ) {
                update_recovery::reconnect_selected_codex(&host).map_err(io::Error::other)?;
            }
            Ok(())
        })();
        // After restore has reattached every holder it could, and before
        // a client is admitted that would restore a chat afresh. A failed or
        // interrupted restore may not have reached a holder yet; a later start
        // saves them instead.
        if restored.is_ok() && !host.lifecycle().taking_up().is_interrupted() {
            save_abandoned_identities(&host);
            // A second daemon over the same data may have stamped panes of
            // chats this one serves with its own proof (#4118).
            workspace::adopt_foreign_panes(&host);
            chat::adopt_resumed_panes(&host);
            unfinished::restored(&host);
        }
        // An open agent's own ID is the daemon's record whatever restore
        // reached, so its pane learns it before any client reads the pane.
        save_agent_pane_identities(&host);
        match restored {
            Ok(()) => Ok(()),
            Err(error) => {
                #[cfg(all(test, target_os = "linux"))]
                observe_fixture_startup("restore error before cleanup", Some(&error.to_string()));
                let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
                if state
                    .terminals
                    .values()
                    .any(|record| !record.handle.is_completed())
                    || state
                        .chats
                        .values()
                        .any(|record| record.handle().owns_work())
                {
                    // Keep the real listener, lease and original owners. A
                    // failed restore is not permission to destroy accepted
                    // replay or start an empty replacement daemon.
                    state.retain_startup_recovery(error.to_string());
                    tracing::error!(%error, "startup retained original ownership; recovery-only listener remains available");
                    Ok(())
                } else {
                    Err(error.into())
                }
            }
        }
    })?;
    host.lifecycle().taking_up().all_settled();
    steps::done("panes");
    let interrupted = host.lifecycle().taking_up().is_interrupted();
    let mut clients = Vec::new();
    #[cfg(target_os = "macos")]
    if let Some(parked) = parked_installed {
        let ready = ready_admission.take();
        let activated = activate_parked_terminals(&host, ready.as_ref(), parked, |deadline| {
            reap_finished(&mut clients);
            match accept_client(
                &listener,
                &host,
                &next_client_id,
                &client_capacity,
                &mut clients,
                #[cfg(all(test, target_os = "linux"))]
                fixture_user.as_ref(),
            ) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    daemon::wait_for_activity_until(&listener, Some(deadline), &[])
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => Ok(()),
                result => result,
            }
        });
        let confirmed = activated.is_ok();
        let adopt_resumed = {
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            if let Err(error) = activated {
                let detail = format!("Could not finish activating the selected terminals: {error}");
                state.retain_startup_recovery(detail.clone());
                tracing::error!(%detail, "retained original terminal custody and checkpoint");
            }
            state.end_parked_update();
            state.set_publishing_startup(false);
            confirmed
                && state.startup_recovery().is_none()
                && !state.shutting_down()
                && !state.is_shutting_down()
        };
        if confirmed {
            update_recovery::publish_archived_proof(&host);
        }
        if adopt_resumed {
            chat::adopt_resumed_panes(&host);
        }
    }
    #[cfg(all(test, target_os = "linux"))]
    observe_fixture_startup("restore complete; release admission", None);
    #[cfg(target_os = "linux")]
    let local_publication = standby
        .as_mut()
        .and_then(daemon::standby::Activated::take_local_publication);
    #[cfg(target_os = "macos")]
    let returning = installed_restoration.as_ref().is_some_and(|restoration| {
        matches!(restoration, InstalledRestoration::Ready { admission, .. } if admission.is_held_return())
    });
    #[cfg(target_os = "linux")]
    let returning = false;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let mut pending_publication = if local_publication.is_some() || returning {
        host.lifecycle().set_publishing_startup(true);
        Some(StartupPublication {
            publication: local_publication,
            _admission: admission,
            #[cfg(target_os = "macos")]
            recovered: installed_restoration,
        })
    } else {
        drop(admission);
        None
    };
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    publish_restored_selection(&host, &mut pending_publication);
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    drop(admission);
    #[cfg(all(test, target_os = "linux"))]
    observe_fixture_startup("admission released", None);
    crate::diagnostics::record(crate::diagnostics::Event::Ready);
    // Restore has settled what an earlier boot left, so the claim needs to name
    // only this one. Until here, a start that ended passed the earlier on, and
    // one whose restore failed or was cut short still must.
    let failed = matches!(
        host.startup_state(),
        crate::terminal_ipc::StartupState::Retained { .. }
    );
    if !failed
        && !crate::daemon::termination_requested()
        && let Some(claim) = &saved_state_claim
    {
        if let Err(error) = claim.serving() {
            tracing::warn!(%error, "could not record that this daemon serves the saved data; if this computer restarts during the next update, cagents may refuse to start");
        } else {
            crate::account::probe::login_path::persist_cached_if_needed();
        }
    }
    // Only once this daemon holds its lease and serves: a start that failed
    // must not leave a later one from a login thinking it started at boot.
    match crate::instance::record_daemon_started_at_boot(&paths.directory) {
        Ok(true) => tracing::info!(
            "started at boot; terminals take the session's variables from the user manager"
        ),
        Ok(false) => {}
        Err(error) => {
            tracing::warn!(%error, "could not record that this daemon started at boot; a daemon replacing it will keep its own environment")
        }
    }
    // After restore, so the first pass covers every conversation it carried.
    if let Err(error) = chat::keep_legacy_codex_listeners_fresh(&host) {
        tracing::warn!(%error, "Codex listeners in the temporary directory will not be kept fresh");
    }
    let tally_host = Arc::downgrade(&host);
    let tally_updates = Arc::clone(host.tally_updates());
    let _tray = crate::tray::start(tally_updates, move || {
        Some(agent_execution::tally(&tally_host.upgrade()?))
    });
    let deferred_maintenance = start_deferred_maintenance();
    let maintenance_wake = deferred_maintenance.wake();
    let mut deferred_maintenance = Some(deferred_maintenance);

    let recovery_only = recovered_prepared
        || interrupted
        || host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .startup_recovery()
            .is_some();
    if recovered_prepared {
        // Nothing starts them later: the recovery's report says so too.
        tracing::warn!(
            "messages between sessions, scheduled runs, automations and the Work board are off \
             after recovering an update; they start with the next start of this daemon"
        );
    }
    if !recovery_only
        && let Err(error) = account_lifecycle::repair_released_home_markers(
            Arc::downgrade(&host),
            Arc::clone(&maintenance_wake),
            DEFERRED_MAINTENANCE_DELAY,
        )
    {
        tracing::warn!(%error, "released account markers will not be repaired automatically");
    }
    #[cfg(feature = "development")]
    update_board::follow_fixture(host.services().update_board());
    if !recovery_only {
        // macOS already uses a disk-backed runtime directory. Its parked
        // update rollback can return directly to the older receipt reader.
        #[cfg(target_os = "linux")]
        if let Err(error) = crate::chat::runtime::start_final_snapshot_storage(&receipt_proof) {
            tracing::warn!(%error, "could not enable disk storage for final retained snapshots");
        }
        if let Err(error) = start_transcript_collection(
            Arc::downgrade(&host),
            Arc::clone(&maintenance_wake),
            DEFERRED_MAINTENANCE_DELAY,
        ) {
            tracing::warn!(%error, "saved transcript cleanup service could not start");
        }
        if let Err(error) = transcript_prune::start(
            Arc::downgrade(&host),
            deferred_maintenance.as_ref().unwrap().wake(),
        ) {
            tracing::warn!(%error, "terminal transcript pruning service could not start");
        }
        let collect_host = Arc::downgrade(&host);
        let runtime_root = paths.directory.clone();
        if let Err(error) = start_runtime_collection(
            collect_host,
            runtime_root,
            recovered_archives.as_ref().map(|scope| scope.0.clone()),
            maintenance_wake,
        ) {
            tracing::warn!(%error, "runtime directory caches will not be reclaimed automatically");
        }
    }
    #[cfg(all(test, target_os = "linux"))]
    observe_fixture_startup("starting automation broker", None);
    steps::done("maintenance");
    let _provider_update_scheduler = if !provider_scheduler_enabled || recovery_only {
        None
    } else {
        match provider_update::Scheduler::start(Arc::downgrade(&host)) {
            Ok(scheduler) => Some(scheduler),
            Err(error) => {
                tracing::warn!(%error, "scheduled provider updates are unavailable");
                None
            }
        }
    };
    // Before anything that starts work: it goes by what these say.
    agent_execution::account_selection::recall_reported_limits(&host);
    let mut automation_broker = if recovery_only || workspace_reopening(&host) {
        None
    } else {
        match automations::start(&host) {
            Ok(broker) => Some(broker),
            Err(error) => {
                tracing::warn!(%error, "scheduled automations are unavailable");
                None
            }
        }
    };
    let mut candidate_startup = CandidateStartupRetry::new(!recovery_only);
    if !recovery_only {
        candidate_startup.attempt(&host, Instant::now(), !workspace_reopening(&host));
    }
    let mut prompt_answering = if recovery_only || workspace_reopening(&host) {
        None
    } else {
        automations::prompts::start(&host)
            .inspect_err(
                |error| tracing::warn!(%error, "answering permission prompts is unavailable"),
            )
            .ok()
    };
    let mut merge_automations = if recovery_only || workspace_reopening(&host) {
        None
    } else {
        automations::merges::start(&host)
            .inspect_err(
                |error| tracing::warn!(%error, "automations started by merges are unavailable"),
            )
            .ok()
    };
    let mut merged_worktree_notices = if recovery_only || workspace_reopening(&host) {
        None
    } else {
        work::merged_notices::start(&host)
            .inspect_err(|error| tracing::warn!(%error, "merged worktree alerts are unavailable"))
            .ok()
    };
    let mut finished_worktrees = if recovery_only || workspace_reopening(&host) {
        None
    } else {
        work::finished::start(&host)
            .inspect_err(
                |error| tracing::warn!(%error, "deleting finished worktrees is unavailable"),
            )
            .ok()
            .flatten()
    };
    steps::done("automations");
    let mut schedule_service = if recovery_only || workspace_reopening(&host) {
        None
    } else {
        schedules::start(&host)
            .inspect_err(|error| tracing::warn!(%error, "scheduled runs are unavailable"))
            .ok()
    };
    #[cfg(all(test, target_os = "linux"))]
    observe_fixture_startup("starting Work board", None);
    steps::done("schedules");
    let mut work_board = if recovery_only {
        None
    } else {
        match work::Service::start(&host) {
            Ok(service) => {
                host.services().set_work(Some(service.handle()));
                Some(service)
            }
            Err(error) => {
                tracing::warn!(%error, "the Work board is unavailable");
                None
            }
        }
    };
    #[cfg(all(test, target_os = "linux"))]
    observe_fixture_startup("starting mailbox courier", None);
    steps::done("Work board");
    let mut courier = if recovery_only || workspace_reopening(&host) {
        None
    } else {
        match agent_execution::mailbox::Courier::start_with_update_fence(&host) {
            Ok(courier) => Some(courier),
            Err(error) => {
                tracing::warn!(%error, "messages between sessions are unavailable");
                agent_execution::continuation::without_courier(&host);
                None
            }
        }
    };

    steps::done("mail");
    let mut account_refresh = None;
    let mut next_version = None;
    if !recovery_only {
        match next_version::start() {
            Ok(keeper) => {
                host.services()
                    .set_next_version(keeper.as_ref().map(next_version::Keeper::handle));
                next_version = keeper;
            }
            Err(error) => tracing::warn!(%error, "new versions will not be prepared"),
        }
        match account_refresh::start(&host) {
            Ok(refresh) => account_refresh = refresh,
            Err(error) => {
                tracing::warn!(%error, "automatic account routing usage will not refresh in the background");
            }
        }
        if let Err(error) = agent_execution::account_workload::start(&host) {
            tracing::warn!(%error, "how fast accounts are used will not be learned");
        }
        if let Err(error) = agent_execution::usage::start(&host) {
            tracing::warn!(%error, "what conversations use will not be counted");
        }
        // Reads the settings of every project once, after an update.
        let payers_host = Arc::clone(&host);
        if let Err(error) = std::thread::Builder::new()
            .name("cagents-project-payers".into())
            .spawn(move || chat::settle_payers(&payers_host))
        {
            tracing::warn!(%error, "what projects pay with is read when a chat starts");
        }
        // An account may have been made before the instructions and skills
        // the person has now. A launch looks again for its own account.
        if let Err(error) = std::thread::Builder::new()
            .name("cagents-account-files".into())
            .spawn(|| {
                if let Err(error) = crate::agent_execution::bundled::share_with_accounts() {
                    tracing::warn!(%error, "accounts get your instructions and skills when they start");
                }
            })
        {
            tracing::warn!(%error, "accounts get your instructions and skills when they start");
        }
        // The first daemon of a boot, if the person opted in, resumes what
        // an earlier boot ran beside the accept loop.
        let resume_host = Arc::downgrade(&host);
        if let Err(error) = std::thread::Builder::new()
            .name("cagents-resume-after-boot".into())
            .spawn(move || agent_execution::resume_after_boot(resume_host))
        {
            tracing::warn!(%error, "sessions will not be resumed now that this computer started");
        }
    }
    #[cfg(all(test, target_os = "linux"))]
    observe_fixture_startup("startup services started", None);
    if let Err(error) = chat::history_retirement::start(&host) {
        tracing::warn!(%error, "Automatic history reader retirement is unavailable");
    }
    if let Err(error) = chat::capacity::provider_retirement::start(&host) {
        tracing::warn!(%error, "Automatic idle provider retirement is unavailable");
    }
    // Restoring a checkpoint above may hold the host for as long as its
    // inventory takes; from here on a hold that long is a deadlock.
    let mut stall_watch = match host.watch(lock::STALL_LIMIT) {
        Ok(watch) => Some(watch),
        Err(error) => {
            tracing::warn!(%error, "a wedged host mutex will not be detected");
            None
        }
    };

    #[cfg(target_os = "linux")]
    if let Some(retry) = &mut workspace_retry {
        retry.begin();
    }

    if interrupted {
        // From here on the shutdown says what is still answered.
        host.lock()
            .unwrap_or_else(|p| p.into_inner())
            .request_shutdown();
    }
    let _supervised = supervised
        .or_else(|| supervision.and_then(|supervision| supervise(supervision, &listener)));
    // One that ends before this couldn't start, though it answered clients.
    // Whoever sees that the start is finished can rely on this being said.
    host.services().supervisor().started();
    if !recovery_only
        && !from_supervisor
        && let Some(broken_current) = replaced_current
    {
        kept::recover_from_broken_current(&host, broken_current);
    }
    taking_up::again::start(&host);
    // It goes by what the supervisor's line says from its first look on, and
    // must be set with the initial board before clients waiting on startup are
    // admitted. The background loop starts right after `open()` so its first
    // step never races `!taking_up().is_open()`.
    let network = match network::prepare(&host) {
        Ok(network) => network,
        Err(error) => {
            tracing::warn!(%error, "this computer won't go on to new versions by itself");
            None
        }
    };
    host.lifecycle().taking_up().open();
    if let Some(network) = network
        && let Err(error) = network.start(&host)
    {
        tracing::warn!(%error, "this computer won't go on to new versions by itself");
    }

    let mut runtime_error = None;
    let mut ordinary_exit_drain: Option<crate::daemon::child_reaper::ExitDrain> = None;
    let mut ordinary_cleanup = None;
    let mut ordinary_cleanup_finished = false;
    let mut cleanup_retries = OwnerCleanupRetries::default();
    let mut listener_retry_at = None;
    // An accept failure is said once until a client is accepted again.
    let mut accept_warned = false;
    let mut sealed_deliveries = None;
    let mut lifecycle = lifecycle::Lifecycle::new();
    steps::done("other services");
    let start = steps::finish();
    tracing::info!(
        instance = crate::instance::NAME,
        socket = %paths.socket.display(),
        answering_ms = start.as_ref().map(|start| start.answering.as_millis() as u64),
        ready_ms = start.as_ref().map(|start| start.ready.as_millis() as u64),
        helpers = start.as_ref().map(|start| start.helpers.count),
        slowest_helper_ms = start.as_ref().map(|start| start.helpers.slowest.as_millis() as u64),
        settled_chats = start.as_ref().map(|start| start.settling.chats),
        settled_runs = start.as_ref().map(|start| start.settling.runs),
        asking_ms = start.as_ref().map(|start| start.settling.asking.as_millis() as u64),
        saving_ms = start.as_ref().map(|start| start.settling.saving.as_millis() as u64),
        parts_ms = start.as_ref().map(|start| start.parts.as_str()),
        "cagents daemon is ready"
    );

    #[cfg(all(test, target_os = "linux"))]
    exit_drain_tests::observe_ready(&host);
    if !retirement_owned_by_updater {
        // This thread must use the actual socket after startup, never a
        // synchronous self-query in listener_before_restore. Its connection
        // is served by the accept loop immediately below.
        if let Err(error) = std::thread::Builder::new()
            .name("cagents-recovery-complete".into())
            .spawn(|| {
                if let Err(error) = crate::update::recovery::refresh_completed_service() {
                    // Durable completion is separate from current daemon
                    // readiness. Keep the serving owners and listener usable.
                    tracing::warn!(%error, "recovery completion proof is unavailable; serving owners were kept");
                }
            })
        {
            tracing::warn!(%error, "recovery completion proof could not be scheduled; serving owners were kept");
        }
    }
    #[cfg(target_os = "linux")]
    acknowledge_standby(standby.take());
    // The settlement thread authenticates the serving socket. Start it only
    // when synchronous startup work is done and the accept loop can answer.
    #[cfg(not(target_os = "macos"))]
    crate::update::settle_as_successor(host.proof().clone());
    if let Some(reception) = reception {
        clients.extend(reception.close());
    }
    loop {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        publish_restored_selection(&host, &mut pending_publication);
        #[cfg(target_os = "macos")]
        if pending_publication.is_none() {
            acknowledge_standby(standby.take());
            if let Some(cutover_checkpoint) = cutover_checkpoint.take() {
                let serving = host
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .proof()
                    .clone();
                let host = Arc::clone(&host);
                crate::update::settle_as_successor(serving, cutover_checkpoint, move || {
                    let state = host.lock().unwrap_or_else(|p| p.into_inner());
                    let mut chats = chat::chat_list_inventory(&state);
                    chats.retain(|session| {
                        state.chats.get(&session.id).is_some_and(|record| {
                            record.handle().owns_work() && !record.handle().is_completed()
                        })
                    });
                    crate::update::CutoverLiveInventory {
                        completed: state.retained_terminal_results(),
                        terminals: state.list_with_lineage(0),
                        chats,
                        adopted_sources: state.upgrade_chats.clone(),
                    }
                });
            }
        }
        reap_finished(&mut clients);
        if daemon::termination_requested() {
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            if daemon::take_termination_edge() {
                state.retry_failed_ordinary_exit_cleanup();
            }
            state.request_shutdown();
        }
        // Read the epoch BEFORE checking absence. A final ticket release
        // between this check and a fatal-listener wait must not be lost.
        let progress_epoch = ordinary_exit_drain
            .as_ref()
            .map(|drain| drain.progress_epoch());
        let exit_requested = host.is_shutting_down();
        if exit_requested {
            drop(account_refresh.take());
            drop(next_version.take());
            drop(deferred_maintenance.take());
            candidate_startup.cancel();
        }
        #[cfg(target_os = "linux")]
        if start_reopened_services && !workspace_reopening(&host) && !exit_requested {
            start_reopened_services = false;
            if !recovery_only
                && host
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .startup_recovery()
                    .is_none()
            {
                candidate_startup.attempt(&host, Instant::now(), true);
                automation_broker = automations::start(&host)
                    .inspect_err(
                        |error| tracing::warn!(%error, "scheduled automations are unavailable"),
                    )
                    .ok();
                prompt_answering = automations::prompts::start(&host)
                    .inspect_err(
                        |error| tracing::warn!(%error, "answering permission prompts is unavailable"),
                    )
                    .ok();
                merge_automations = automations::merges::start(&host)
                    .inspect_err(
                        |error| tracing::warn!(%error, "automations started by merges are unavailable"),
                    )
                    .ok();
                merged_worktree_notices = work::merged_notices::start(&host)
                    .inspect_err(
                        |error| tracing::warn!(%error, "merged worktree alerts are unavailable"),
                    )
                    .ok();
                finished_worktrees = work::finished::start(&host)
                    .inspect_err(
                        |error| tracing::warn!(%error, "deleting finished worktrees is unavailable"),
                    )
                    .ok()
.flatten();
                schedule_service = schedules::start(&host)
                    .inspect_err(|error| tracing::warn!(%error, "scheduled runs are unavailable"))
                    .ok();
                courier = agent_execution::mailbox::Courier::start_with_update_fence(&host)
                    .inspect_err(|error| {
                        tracing::warn!(%error, "messages between sessions are unavailable");
                        agent_execution::continuation::without_courier(&host);
                    })
                    .ok();
            } else {
                candidate_startup.cancel();
            }
        }
        if !exit_requested && candidate_startup.is_due(Instant::now()) {
            if host
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .startup_recovery()
                .is_some()
            {
                candidate_startup.cancel();
            } else {
                candidate_startup.attempt(&host, Instant::now(), !workspace_reopening(&host));
            }
        }
        if let Some(drain) = &ordinary_exit_drain {
            if let Some(receive) = &ordinary_cleanup {
                match std::sync::mpsc::Receiver::try_recv(receive) {
                    Ok((finished, result)) => {
                        ordinary_cleanup = None;
                        ordinary_cleanup_finished = finished;
                        if let Some(error) = result {
                            if finished {
                                runtime_error = Some(error);
                            } else {
                                cleanup_retries.record_failure(&host, &error);
                            }
                        }
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => {}
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        // The attempt ended without proof. Reconcile current
                        // custody through the same gates as the first attempt.
                        ordinary_cleanup = None;
                        let error = io::Error::other("Ordinary owner cleanup stopped");
                        cleanup_retries.record_failure(&host, &error);
                        runtime_error = Some(error);
                    }
                }
            }
            if !ordinary_cleanup_finished
                && ordinary_cleanup.is_none()
                && cleanup_retries.prepare_attempt(
                    Instant::now(),
                    &mut host.lock().unwrap_or_else(|p| p.into_inner()),
                )
            {
                let owner = Arc::clone(&host);
                let (send, receive) = std::sync::mpsc::sync_channel(1);
                match spawn_owner_cleanup(move || {
                    let _wake = WakeOnOwnerCleanupExit;
                    // During unwind, disconnect before waking the listener.
                    let result_sender = send;
                    #[cfg(all(test, target_os = "linux"))]
                    exit_drain_tests::owner_cleanup_tests::unwind_before_owner_cleanup();
                    chat::retained_actor::settle_startups_for_exit(&owner);
                    let mut error = None;
                    let finished = finish_shutdown_owners(&owner, &mut error, false);
                    let _ = result_sender.send((finished, error));
                }) {
                    Ok(_) => ordinary_cleanup = Some(receive),
                    Err(error) => {
                        cleanup_retries.record_failure(&host, &error);
                        runtime_error = Some(error);
                    }
                }
            }
            // Restored originals can lack a local reaper credit. Their
            // independent parent/startup proof must settle before either
            // ordinary teardown or the terminal-child absence seal authorizes
            // returning from the daemon.
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            if ordinary_cleanup_finished
                && !state.ordinary_exit_cleanup_blocked()
                && chat::retained_actor::startups_settled_for_exit(&state)
                && drain.try_seal_absence()
            {
                // The startup/reply guard, core seal and registration/reply
                // acquisition fence share this one HostMutex transaction.
                host.lifecycle().set_shutdown_waiting(None);
                sealed_deliveries = Some(state.close_ordinary_exit_registration());
                break;
            }
            if ordinary_cleanup_finished {
                let waiting = if state.ordinary_exit_cleanup_blocked() {
                    "in-flight close replies or terminal retirements".into()
                } else if !chat::retained_actor::startups_settled_for_exit(&state) {
                    "pending native helpers to settle".into()
                } else {
                    format!("processes to exit ({})", drain.pending_description())
                };
                host.lifecycle().set_shutdown_waiting(Some(waiting));
            }
        } else if exit_requested {
            match begin_ordinary_exit(&host, runtime_error.is_none()) {
                OrdinaryExit::WaitingForControl => {
                    host.lifecycle()
                        .set_shutdown_waiting(Some("in-flight daemon requests".into()));
                }
                OrdinaryExit::CommittedUpgrade => {
                    daemon::supervision::SERVICE.leave();
                    break;
                }
                OrdinaryExit::Draining(drain) => {
                    // One that ends because its listener broke comes back.
                    if runtime_error.is_none() {
                        daemon::supervision::SERVICE.leave();
                    }
                    ordinary_exit_drain = Some(drain);

                    // Stop autonomous producers once, then use the original
                    // cleanup paths, outside control admission.
                    #[cfg(target_os = "linux")]
                    drop(workspace_retry.take());
                    drop(deferred_maintenance.take());
                    drop(stall_watch.take());
                    // Before the broker, which starts its runs.
                    drop(prompt_answering.take());
                    drop(merge_automations.take());
                    drop(merged_worktree_notices.take());
                    drop(finished_worktrees.take());
                    drop(automation_broker.take());
                    drop(schedule_service.take());
                    drop(courier.take());
                    if daemon::termination_requested() {
                        // Before the agents end, so that what they then report
                        // doesn't settle work nobody asked to stop.
                        agent_execution::continuation::cut_off_at_exit(&host);
                    }
                    host.services().set_work(None);
                    drop(work_board.take());
                    tracing::info!(pending = %ordinary_exit_drain.as_ref().unwrap().pending_description(),
                        "ordinary daemon exit retains its listener and lease until exact child absence is sealed");
                    continue;
                }
            }
        }

        let waiting_for_control = exit_requested && ordinary_exit_drain.is_none();
        let lifecycle_deadline = if waiting_for_control {
            None
        } else {
            lifecycle.maintain(&host, client_capacity.active.load(Ordering::Acquire) != 0)
        };
        let deadline = lifecycle_deadline
            .into_iter()
            .chain(cleanup_retries.retry_at)
            .chain(candidate_startup.retry_at())
            .min();
        if !exit_requested && host.is_shutting_down() {
            #[cfg(all(test, target_os = "linux"))]
            exit_drain_tests::lifecycle_retention_tests::observe_lifecycle_idle_shutdown();
            // A newly requested idle exit must try the writer before waiting
            // for new socket activity.
            continue;
        }
        let holders = if waiting_for_control {
            &[]
        } else {
            lifecycle.waiting_holders()
        };
        if let Some(probe_at) = listener_retry_at.take()
            && Instant::now() < probe_at
        {
            listener_retry_at = Some(probe_at);
            let wake_at = deadline.map_or(probe_at, |deadline| deadline.min(probe_at));
            if daemon::wait_for_wake_until(wake_at, holders).is_err() {
                thread::sleep(Duration::from_secs(1));
            }
            continue;
        }
        // Whoever connects from now on waits at the socket for the next daemon.
        if host.control_gate().is_closed() {
            parting::shut_out();
        }
        let fatal = match accept_client(
            &listener,
            &host,
            &next_client_id,
            &client_capacity,
            &mut clients,
            #[cfg(all(test, target_os = "linux"))]
            fixture_user.as_ref(),
        ) {
            Ok(()) => {
                accept_warned = false;
                None
            }
            // Nothing is pending. Park until a peer connects, a client thread
            // exits, a holder exits, a signal arrives, or a scheduled deadline
            // expires. There is no periodic polling timer.
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                daemon::wait_for_activity_until(&listener, deadline, holders).err()
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => None,
            Err(error) if crate::descriptor::transient_accept_error(&error) => {
                if !accept_warned {
                    tracing::warn!(%error, "could not accept a client; retrying");
                }
                accept_warned = true;
                listener_retry_at = Some(Instant::now() + Duration::from_millis(100));
                None
            }
            Err(error) => Some(error),
        };
        if let Some(error) = fatal {
            let cleanup_blocked = {
                let state = host.lock().unwrap_or_else(|p| p.into_inner());
                state.ordinary_exit_cleanup_blocked()
                    || (ordinary_exit_drain.is_some() && !ordinary_cleanup_finished)
            };
            if cleanup_blocked {
                // Preserve 1204's same-listener recovery on a broken socket.
                // A restored owner may have no reaper epoch to wait for.
                tracing::error!(%error, "recovery listener failed while original ownership remains retained");
                runtime_error = Some(error);
                let delay = if ordinary_exit_drain.is_some() {
                    OwnerCleanupRetries::COOLDOWN
                } else {
                    Duration::from_millis(100)
                };
                listener_retry_at = Some(Instant::now() + delay);
                continue;
            }
            if let Some(drain) = &ordinary_exit_drain {
                tracing::error!(%error, pending = %drain.pending_description(),
                    "listener unavailable while original child custody remains; retaining daemon and lease");
                runtime_error = Some(error);
                drain.wait_for_progress(progress_epoch.expect("active ordinary exit epoch"));
                continue;
            }
            host.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .request_shutdown();
            runtime_error = Some(error);
            // Arm ordinary absence before any return/drop; a committed
            // successor transfer still takes the saved bypass above.
            continue;
        }
    }

    drop(account_refresh.take());
    drop(next_version.take());
    drop(deferred_maintenance.take());
    #[cfg(target_os = "linux")]
    drop(workspace_retry.take());
    tracing::info!("cagents daemon is shutting down");
    for stats in host.lock_contention_snapshot() {
        if stats.contended_acquisitions > 0 {
            tracing::info!(
                lock = stats.name,
                acquisitions = stats.acquisitions,
                contended = stats.contended_acquisitions,
                total_wait_ms = stats.total_wait_us / 1_000,
                max_wait_ms = stats.max_wait_us / 1_000,
                "daemon lock contention summary"
            );
        }
    }
    if ordinary_exit_drain.is_some() {
        // Already fenced atomically with the final startup/core absence check.
        // Late accepted threads receive an already-closed queue, while the
        // original writer drains every correlated checked-Close reply first.
        let deliveries = sealed_deliveries.expect("ordinary exit sealed its delivery fence");
        close_shutdown_deliveries(&host, &deliveries);
    } else {
        // The committed-successor path keeps its existing intentional transfer
        // behavior and never seals absence or closes reaper admission.
        drop(stall_watch);
        drop(prompt_answering);
        drop(merge_automations);
        drop(merged_worktree_notices);
        drop(finished_worktrees);
        drop(automation_broker);
        drop(schedule_service);
        drop(courier);
        host.services().set_work(None);
        drop(work_board);
        finish_shutdown_owners(&host, &mut runtime_error, true);
    }
    for client in clients {
        let _ = client.join();
    }
    // Healthy originals deliberately handed to a successor may outlive us.
    // A suspended or failed handoff must not be reported as proved cleanup.
    if let Some(error) = crate::daemon::child_reaper::retained_custody_error() {
        tracing::error!(%error, "daemon shutdown retained unconfirmed original child custody");
        runtime_error.get_or_insert_with(|| io::Error::other(error));
    }
    match runtime_error {
        Some(error) => Err(error.into()),
        None => Ok(()),
    }
}

enum OrdinaryExit {
    WaitingForControl,
    CommittedUpgrade,
    Draining(crate::daemon::child_reaper::ExitDrain),
}

#[derive(Default)]
struct OwnerCleanupRetries {
    failed_attempts: u8,
    retry_at: Option<Instant>,
}

impl OwnerCleanupRetries {
    const BACKOFF: [Duration; 2] = [Duration::from_millis(100), Duration::from_millis(400)];
    const MAX_FAILURES: u8 = Self::BACKOFF.len() as u8 + 1;
    const COOLDOWN: Duration = Duration::from_secs(30);

    fn prepare_attempt(&mut self, now: Instant, state: &mut HostState) -> bool {
        if state.take_ordinary_exit_cleanup_retry() {
            *self = Self::default();
        }
        if self.retry_at.is_some_and(|retry_at| now < retry_at) {
            return false;
        }
        // A custody blocker may still prevent the retry. Its own wake will
        // bring us back, so don't keep the expired deadline armed.
        self.retry_at = None;
        if state.ordinary_exit_cleanup_blocked() {
            return false;
        }
        state.begin_ordinary_exit_cleanup_attempt();
        true
    }

    fn record_failure(&mut self, host: &SharedHost, error: &io::Error) {
        self.failed_attempts = (self.failed_attempts + 1).min(Self::MAX_FAILURES);
        host.lifecycle()
            .set_shutdown_waiting(Some(format!("cleanup retry after failure: {error}")));
        if let Some(delay) = Self::BACKOFF.get(usize::from(self.failed_attempts - 1)) {
            tracing::error!(name: "shutdown_cleanup_retry", %error, failed_attempts = self.failed_attempts, "Ordinary owner cleanup attempt failed; scheduling retry");
            self.retry_at = Some(Instant::now() + *delay);
        } else {
            self.retry_at = Some(Instant::now() + Self::COOLDOWN);
            host.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .fail_ordinary_exit_cleanup(self.failed_attempts);
            tracing::error!(name: "shutdown_cleanup_blocked", %error, failed_attempts = self.failed_attempts, "Ordinary owner cleanup failed; retaining daemon and lease and switching to slow retries");
        }
    }
}

#[derive(Debug)]
struct CandidateStartupRetry {
    need_open: bool,
    need_repair: bool,
    attempts: u8,
    backoff: service::Backoff,
    retry_at: Option<Instant>,
}

impl CandidateStartupRetry {
    const FIRST_DELAY: Duration = Duration::from_millis(250);
    const MAX_DELAY: Duration = Duration::from_secs(5);
    const MAX_ATTEMPTS: u8 = 12;

    fn new(enabled: bool) -> Self {
        Self {
            need_open: enabled,
            need_repair: enabled,
            attempts: 0,
            backoff: service::Backoff::new(Self::FIRST_DELAY),
            retry_at: None,
        }
    }

    fn retry_at(&self) -> Option<Instant> {
        self.retry_at
    }

    fn is_due(&self, now: Instant) -> bool {
        self.retry_at.is_some_and(|at| now >= at)
    }

    fn cancel(&mut self) {
        self.need_open = false;
        self.need_repair = false;
        self.retry_at = None;
    }

    fn attempt(&mut self, host: &SharedHost, now: Instant, workspace_ready: bool) {
        self.step_with(
            now,
            workspace_ready,
            || {
                candidates::Handle::open_for_startup().map(|handle| {
                    host.services().set_candidates(Some(handle));
                })
            },
            || candidates::repair_pending_feedback(host),
        );
    }

    fn step_with(
        &mut self,
        now: Instant,
        workspace_ready: bool,
        open: impl FnOnce() -> Result<(), candidates::OpenError>,
        repair: impl FnOnce() -> Result<bool, String>,
    ) {
        self.retry_at = None;
        if self.need_open {
            match open() {
                Ok(()) => {
                    self.need_open = false;
                    self.attempts = 0;
                    self.backoff.succeed();
                }
                Err(error) if !error.retryable => {
                    tracing::warn!(error = %error.message, "candidates are unavailable");
                    self.cancel();
                    return;
                }
                Err(error) => {
                    self.schedule_retry(now, "candidates are unavailable", Some(&error.message));
                    return;
                }
            }
        }
        if !self.need_repair || !workspace_ready {
            return;
        }
        match repair() {
            Ok(false) => {
                self.need_repair = false;
                self.attempts = 0;
                self.backoff.succeed();
            }
            Ok(true) => {
                self.schedule_retry(
                    now,
                    "interrupted candidate feedback is busy and waiting to settle",
                    None,
                );
            }
            Err(error) => {
                self.schedule_retry(
                    now,
                    "could not inspect interrupted candidate feedback",
                    Some(&error),
                );
            }
        }
    }

    fn schedule_retry(&mut self, now: Instant, context: &'static str, error: Option<&str>) {
        if self.attempts >= Self::MAX_ATTEMPTS {
            match error {
                Some(error) => {
                    tracing::warn!(%error, attempts = self.attempts, "{context}; giving up");
                }
                None => tracing::warn!(attempts = self.attempts, "{context}; giving up"),
            }
            self.cancel();
            return;
        }
        self.attempts += 1;
        let delay = self.backoff.fail().min(Self::MAX_DELAY);
        self.retry_at = Some(now + delay);
        let retry_ms = delay.as_millis() as u64;
        match error {
            Some(error) => tracing::warn!(
                %error,
                attempt = self.attempts,
                retry_ms,
                "{context}; retrying"
            ),
            None => tracing::debug!(attempt = self.attempts, retry_ms, "{context}; retrying"),
        }
    }
}

fn spawn_owner_cleanup(work: impl FnOnce() + Send + 'static) -> io::Result<JoinHandle<()>> {
    #[cfg(all(test, target_os = "linux"))]
    exit_drain_tests::owner_cleanup_tests::observe_owner_cleanup_spawn()?;
    thread::Builder::new()
        .name("cagents-shutdown-owners".into())
        .spawn(work)
}

struct WakeOnOwnerCleanupExit;

impl Drop for WakeOnOwnerCleanupExit {
    fn drop(&mut self) {
        daemon::wake();
    }
}

/// The shutdown latch and an upgrade's final admission share HostState.
/// Keep inspection open while previously admitted operations still finish.
fn begin_ordinary_exit(host: &SharedHost, listener_available: bool) -> OrdinaryExit {
    let gate = {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state.has_committed_upgrade() {
            return OrdinaryExit::CommittedUpgrade;
        }
        state.begin_ordinary_exit_control();
        chat::retained_actor::cancel_startups_for_exit(&state);
        Arc::clone(&state.control_gate)
    };
    let Some(_control) = gate.exit_exclusive(listener_available) else {
        return OrdinaryExit::WaitingForControl;
    };
    let drain = crate::daemon::child_reaper::begin_exit_drain();
    host.lock()
        .unwrap_or_else(|p| p.into_inner())
        .begin_ordinary_exit_cleanup();
    OrdinaryExit::Draining(drain)
}

fn close_shutdown_deliveries(host: &SharedHost, deliveries: &[Arc<delivery::DeliveryQueue>]) {
    for delivery in deliveries {
        // A client with a request still in hand doesn't hear that it was left
        // undone.
        delivery.part(host.proof());
        delivery.close_after_drain();
    }
}

/// Ordinary cleanup checks current custody before waiting for original tickets.
/// Successor cleanup preserves the original notification-before-terminal order.
fn finish_shutdown_owners(
    host: &SharedHost,
    runtime_error: &mut Option<io::Error>,
    close_deliveries: bool,
) -> bool {
    // That the person confirmed the exit is on disk before their agents end by
    // it, or a daemon killed meanwhile would leave them to the next as cut off.
    if let Some(unfinished) = host.services().unfinished() {
        unfinished.keep();
    }
    let (handles, deliveries) = {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        if !close_deliveries && state.ordinary_exit_cleanup_blocked() {
            return false;
        }
        state.graceful_shutdown()
    };
    if let Err(error) = finish_chat_shutdown(host) {
        tracing::error!(%error, "daemon shutdown left unconfirmed ownership; recovery evidence retained");
        *runtime_error = Some(io::Error::other(error));
    }
    if close_deliveries {
        close_shutdown_deliveries(host, &deliveries);
    }
    if !handles.is_empty() {
        host.lifecycle()
            .set_shutdown_waiting(Some(format!("{} terminal(s) to close", handles.len())));
    }
    for result in finish_terminal_shutdown(&handles) {
        if let Err(error) = result {
            tracing::error!(%error, "daemon terminal shutdown left unconfirmed ownership; recovery evidence retained");
            *runtime_error = Some(io::Error::other(format!(
                "terminal shutdown left unconfirmed ownership: {error}"
            )));
        }
    }
    if runtime_error.is_none() {
        host.lifecycle().set_shutdown_waiting(None);
    }
    if !close_deliveries {
        // Timing out did not transfer custody. Retain the lease and let the
        // ordinary exit loop retry, just as for an unsettled archive.
        if host.services().chat_workers().pending() != 0 {
            return false;
        }
        let archive = host.exited_queue_archive();
        if let Err(error) = archive.preserve_on_exit() {
            *runtime_error = Some(io::Error::other(format!(
                "could not preserve queued chat input before shutdown: {error}"
            )));
            return false;
        }
    }
    true
}

fn finish_terminal_shutdown(
    handles: &[crate::terminal::TerminalHandle],
) -> Vec<Result<(), crate::terminal::TerminalSendError>> {
    finish_terminal_shutdown_at(handles, std::time::Instant::now(), |handle, deadline| {
        #[cfg(all(test, target_os = "linux"))]
        exit_drain_tests::owner_cleanup_tests::unwind_after_terminal_shutdown_requested(handle);
        handle.shutdown_until(deadline)
    })
}

fn finish_terminal_shutdown_at(
    handles: &[crate::terminal::TerminalHandle],
    started: std::time::Instant,
    wait: impl Fn(
        &crate::terminal::TerminalHandle,
        std::time::Instant,
    ) -> Result<(), crate::terminal::TerminalSendError>,
) -> Vec<Result<(), crate::terminal::TerminalSendError>> {
    // Request and register every original before waiting on any one worker.
    // Every join budget counts from this one instant, so the batch, including
    // pending joins, ends within the longest budget: an unfinished owner
    // cannot consume another join budget per sibling.
    for handle in handles {
        handle.request_shutdown();
    }
    handles
        .iter()
        .map(|handle| wait(handle, started + handle.shutdown_join_budget()))
        .collect()
}

// One budget for the daemon's outstanding local joins, including workers
// no longer in the inventory. Explicit closes still prove their own teardown.
const CHAT_JOIN_WAIT: Duration =
    Duration::from_secs(30).saturating_add(crate::chat::TERMINATE_GRACE);

fn finish_chat_shutdown(host: &SharedHost) -> Result<(), String> {
    finish_chat_shutdown_until(host, Instant::now() + CHAT_JOIN_WAIT)
}

fn finish_chat_shutdown_until(host: &SharedHost, deadline: Instant) -> Result<(), String> {
    let workers = host.services().chat_workers();
    workers.seal();
    let (chats, upgrading) = {
        let state = host.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        (
            state
                .chats
                .values()
                .map(|record| {
                    (
                        record.session(),
                        record.handle(),
                        record.execution_instance(),
                    )
                })
                .collect::<Vec<_>>(),
            state.has_committed_upgrade(),
        )
    };
    // The next daemon opens each with the permission mode it has now.
    let ids: Vec<_> = chats.iter().map(|(session, _, _)| session.id).collect();
    agent_execution::continuation::last_looks_at_exit(host, &ids);
    agent_execution::continuation::owe_ended_modes(host, &chats);
    if !upgrading && let Some(registry) = host.services().execution_registry() {
        registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .set_stopping();
    }
    let mut result = state::finish_upgrade_until(host, deadline);
    for (session, chat, instance) in chats {
        if !upgrading {
            host.lifecycle().set_shutdown_waiting(Some(format!(
                "{} chat {} to close",
                session.launch.provider.label(),
                session.id
            )));
        }
        #[cfg(target_os = "linux")]
        let mut workspace_commit_deferred = false;
        #[cfg(not(target_os = "linux"))]
        let workspace_commit_deferred = false;
        // A committed upgrade transfers ownership, including when the final
        // checkpoint write fails. Explicit Stop/Close still tears down the
        // provider; exiting the upgrading daemon must not undo preservation.
        let closed = if upgrading && chat.native_continuity().retains_provider() {
            chat.preserve_for_restart()
        } else {
            chat.decide_detached_work(agent_execution::detached_work_on_close(host, session.id));
            chat.close()
        }
        .and_then(|()| {
            agent_execution::flush_observations(host, session.id, instance)?;
            if upgrading {
                return Ok(());
            }
            // Closing the provider leaves its retained helper alive until
            // final outcomes are durably committed and ACKed. A paired CLI
            // view closes first, with the proof its resume requires.
            chat::retained_actor::close_paired_view(host, session.id)?;
            #[cfg(target_os = "linux")]
            {
                workspace_commit_deferred =
                    chat::retained_actor::defer_proved_shutdown(host, &chat, &session)?;
            }
            if workspace_commit_deferred {
                Ok(())
            } else {
                chat::retained_actor::finish_close(host, &chat, &session)
            }
        });
        match closed {
            Ok(()) if !upgrading => {
                {
                    let state = host.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    // An already-acknowledged helper outbox can be empty at
                    // close even though its published request is still unread.
                    if state
                        .chats
                        .get(&session.id)
                        .is_some_and(|record| record.handle().same_attachment(&chat))
                        && let Some(notifications) = state.services.notifications()
                    {
                        notifications.clear_session_waiting(session.id);
                    }
                }
                // Ordinary shutdown proved this exact provider stopped. End its
                // delegated authority and runs before a new daemon can resume
                // the UI descriptor with another proof; absence alone cannot do
                // this. The agent, pane and channel stay so it resumes in place.
                if !workspace_commit_deferred
                    && let Err(error) = agent_execution::stopped(host, &session)
                {
                    tracing::warn!(%error, "delegated provider stop was not saved");
                    if result.is_ok() {
                        result = Err(error);
                    }
                }
            }
            Err(error) => {
                tracing::warn!(%error, "provider shutdown was not confirmed");
                if result.is_ok() {
                    result = Err(format!(
                        "Provider {} shutdown was not confirmed: {error}",
                        session.id
                    ));
                }
            }
            Ok(()) => {}
        }
    }
    // Also drain after a failed upgrade, whose checkpoint may have failed
    // before its own wait. An earlier failure must not skip this wait.
    result.and(workers.wait_until(deadline))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_collection_stops_before_the_saved_state_claim_is_released() {
        let allowed = Arc::new(Mutex::new(true));
        let collection = RecoveredArchiveCollection(allowed.clone());
        let active_pass = allowed.lock().unwrap();
        let (stopping, started) = std::sync::mpsc::channel();
        let (released, finished) = std::sync::mpsc::channel();
        thread::scope(|scope| {
            scope.spawn(move || {
                stopping.send(()).unwrap();
                drop(collection);
                released.send(()).unwrap();
            });
            started
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            let premature = finished.recv_timeout(std::time::Duration::from_millis(100));
            drop(active_pass);
            assert_eq!(premature, Err(std::sync::mpsc::RecvTimeoutError::Timeout));
            finished
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
        });
        assert!(!*allowed.lock().unwrap());
    }

    /// A panicking pass must not end collection: the next pass still runs,
    /// and the collector stops only once the host is gone.
    #[test]
    fn a_panicking_runtime_collection_pass_runs_again() {
        let host = service::test_host();
        let (passes, passed) = std::sync::mpsc::channel();
        let collector = runtime_collector(
            Arc::downgrade(&host),
            Arc::new(wake::Wake::default()),
            Duration::ZERO,
            std::time::Duration::from_millis(1),
            move |_host, first| {
                passes.send(first).unwrap();
                if first {
                    panic!("first collection pass fails");
                }
            },
        )
        .unwrap();
        let prompt = std::time::Duration::from_secs(10);
        assert_eq!(passed.recv_timeout(prompt), Ok(true));
        assert_eq!(passed.recv_timeout(prompt), Ok(false));
        assert!(!collector.is_finished());
        drop(host);
        collector
            .join()
            .expect("the collector stops once the host is gone");
    }

    #[test]
    fn runtime_collector_defers_initial_delay_and_cancels_without_pinning_host() {
        // Cancelling before the initial delay skips the first pass and never
        // upgrades Weak<HostLock>.
        let host = service::test_host();
        let wake = Arc::new(wake::Wake::default());
        let maintenance = DeferredMaintenance {
            wake: Arc::clone(&wake),
        };
        let ran = Arc::new(AtomicUsize::new(0));
        let ran_in_worker = Arc::clone(&ran);
        let collector = runtime_collector(
            Arc::downgrade(&host),
            wake,
            Duration::from_secs(60),
            Duration::from_secs(60),
            move |_host, _| {
                ran_in_worker.fetch_add(1, Ordering::SeqCst);
            },
        )
        .unwrap();
        assert_eq!(Arc::strong_count(&host), 1);
        let stopping = Instant::now();
        drop(maintenance);
        collector.join().unwrap();
        assert!(
            stopping.elapsed() < Duration::from_secs(5),
            "runtime collector did not cancel promptly before initial delay"
        );
        assert_eq!(ran.load(Ordering::SeqCst), 0);

        // Once the initial delay elapses, the pass runs, drops its HostLock
        // reference before parking in the periodic interval, and cancels
        // promptly on stop.
        let wake = Arc::new(wake::Wake::default());
        let maintenance = DeferredMaintenance {
            wake: Arc::clone(&wake),
        };
        let (passes, passed) = std::sync::mpsc::channel();
        let started = Instant::now();
        let collector = runtime_collector(
            Arc::downgrade(&host),
            wake,
            Duration::from_millis(150),
            Duration::from_secs(60),
            move |_host, first| {
                passes.send((first, Instant::now())).unwrap();
            },
        )
        .unwrap();
        let (first, ran_at) = passed
            .recv_timeout(Duration::from_secs(5))
            .expect("runtime collector should run after initial delay");
        assert!(first);
        assert!(
            ran_at.saturating_duration_since(started) >= Duration::from_millis(100),
            "runtime collector ran before initial delay elapsed: {:?}",
            ran_at.saturating_duration_since(started)
        );
        // Wait briefly for the worker to return from `pass` and drop its clone
        // of `SharedHost` before asserting the strong count is back to 1.
        let deadline = Instant::now() + Duration::from_secs(5);
        while Arc::strong_count(&host) != 1 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            Arc::strong_count(&host),
            1,
            "runtime collector must not hold HostLock across periodic waits"
        );
        let stopping = Instant::now();
        drop(maintenance);
        collector.join().unwrap();
        assert!(
            stopping.elapsed() < Duration::from_secs(5),
            "runtime collector did not cancel promptly during interval"
        );
        assert_eq!(
            passed.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected),
            "runtime collector ran an extra pass during cancellation"
        );
    }

    #[test]
    fn client_capacity_is_atomic_and_released_by_permit_drop() {
        let capacity = ClientCapacity::new(2);
        let first = capacity.try_acquire().unwrap();
        let second = capacity.try_acquire().unwrap();
        assert!(capacity.try_acquire().is_none());
        assert_eq!(capacity.active.load(Ordering::Acquire), 2);

        drop(first);
        let replacement = capacity.try_acquire().unwrap();
        assert_eq!(capacity.active.load(Ordering::Acquire), 2);

        drop(second);
        drop(replacement);
        assert_eq!(capacity.active.load(Ordering::Acquire), 0);
    }

    /// A refusal must be readable as a protocol error. Shutting the socket
    /// without a frame made a capacity limit indistinguishable from a dead
    /// daemon, and the client reported a lost connection instead.
    #[test]
    fn a_refused_client_reads_a_capacity_error_before_the_socket_closes() {
        let (mut client, server) = UnixStream::pair().unwrap();
        let host: SharedHost = Arc::new(crate::host::state::HostLock::new(HostState::new(
            crate::model::HostSessionProof {
                host_session_id: crate::model::HostSessionId::new("session"),
                boot_id: crate::model::BootId::new("boot"),
                host_incarnation: crate::model::HostIncarnation::new("incarnation"),
            },
        )));
        let capacity = ClientCapacity::new(1);
        let _permit = capacity.try_acquire().unwrap();
        assert!(capacity.try_acquire().is_none());

        refuse_at_capacity(&host, server, &capacity);

        let envelope = crate::terminal_ipc::read_frame::<ServerEnvelope>(&mut client)
            .unwrap()
            .unwrap();
        assert_eq!(envelope.request_id, None);
        let ServerMessage::Error(error) = envelope.message else {
            panic!("a refused client was not told why");
        };
        assert_eq!(error.code, ProtocolErrorCode::QueueFull);
        assert!(!error.retryable);
        assert!(error.message.contains("client connections"));
        assert!(
            crate::terminal_ipc::read_frame::<ServerEnvelope>(&mut client)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn a_deferred_collection_waits_initial_delay_and_cancels_promptly() {
        // Cancelling before the initial delay skips the first pass entirely.
        let wake = Arc::new(wake::Wake::default());
        let maintenance = DeferredMaintenance {
            wake: Arc::clone(&wake),
        };
        let ran = Arc::new(AtomicUsize::new(0));
        let ran_in_worker = Arc::clone(&ran);
        let worker = start_deferred_collection_with(
            "cagents-test-collect",
            "test leftovers",
            wake,
            Duration::from_secs(60),
            Duration::from_secs(60),
            move || {
                ran_in_worker.fetch_add(1, Ordering::SeqCst);
                Ok(0)
            },
        )
        .unwrap();
        let stopping = Instant::now();
        drop(maintenance);
        worker.join().unwrap();
        assert!(
            stopping.elapsed() < Duration::from_secs(5),
            "deferred collection did not cancel promptly before initial delay"
        );
        assert_eq!(ran.load(Ordering::SeqCst), 0);

        // Once the initial delay elapses, collection runs and then cancels
        // promptly while parked in the periodic interval.
        let wake = Arc::new(wake::Wake::default());
        let maintenance = DeferredMaintenance {
            wake: Arc::clone(&wake),
        };
        let (passes, passed) = std::sync::mpsc::channel();
        let started = Instant::now();
        let worker = start_deferred_collection_with(
            "cagents-test-collect",
            "test leftovers",
            wake,
            Duration::from_millis(150),
            Duration::from_secs(60),
            move || {
                passes.send(Instant::now()).unwrap();
                Ok(0)
            },
        )
        .unwrap();
        let first_pass = passed
            .recv_timeout(Duration::from_secs(5))
            .expect("collection should run after initial delay");
        assert!(
            first_pass.saturating_duration_since(started) >= Duration::from_millis(100),
            "collection ran before initial delay elapsed: {:?}",
            first_pass.saturating_duration_since(started)
        );
        let stopping = Instant::now();
        drop(maintenance);
        worker.join().unwrap();
        assert!(
            stopping.elapsed() < Duration::from_secs(5),
            "deferred collection did not cancel promptly during interval"
        );
        assert_eq!(
            passed.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected),
            "collection ran an extra pass during cancellation"
        );
    }

    #[test]
    fn candidate_startup_retry_handles_permanent_refusal_transient_open_and_busy_repair() {
        let t0 = Instant::now();

        // Permanent open refusals (such as a newer schema) never retry.
        let mut permanent = CandidateStartupRetry::new(true);
        let mut repair_calls = 0;
        permanent.step_with(
            t0,
            true,
            || {
                Err(candidates::OpenError {
                    message: "newer version".into(),
                    retryable: false,
                })
            },
            || {
                repair_calls += 1;
                Ok(false)
            },
        );
        assert_eq!(permanent.retry_at(), None);
        assert_eq!(repair_calls, 0);

        // Transient open errors back off, defer repair until workspace is ready,
        // and reschedule repair while StoreBusy or transient errors remain.
        let mut retry = CandidateStartupRetry::new(true);
        let mut open_calls = 0;
        let mut repair_calls = 0;
        retry.step_with(
            t0,
            false,
            || {
                open_calls += 1;
                Err(candidates::OpenError {
                    message: "database is locked".into(),
                    retryable: true,
                })
            },
            || {
                repair_calls += 1;
                Ok(false)
            },
        );
        let first = CandidateStartupRetry::FIRST_DELAY;
        let t1 = retry
            .retry_at()
            .expect("transient open should schedule retry");
        assert_eq!(t1.duration_since(t0), first);
        assert_eq!(open_calls, 1);
        assert_eq!(repair_calls, 0);

        // Open succeeds while workspace is still reopening: no spin deadline yet.
        retry.step_with(
            t1,
            false,
            || {
                open_calls += 1;
                Ok(())
            },
            || {
                repair_calls += 1;
                Ok(false)
            },
        );
        assert_eq!(retry.retry_at(), None);
        assert_eq!(open_calls, 2);
        assert_eq!(repair_calls, 0);

        // Workspace finishes reopening; repair hits StoreBusy (Ok(true)), then
        // a transient error, then settles (Ok(false)).
        let t2 = t1 + Duration::from_secs(1);
        retry.step_with(
            t2,
            true,
            || panic!("open must not run again once succeeded"),
            || {
                repair_calls += 1;
                Ok(true)
            },
        );
        let t3 = retry
            .retry_at()
            .expect("busy repair should schedule a retry");
        assert_eq!(t3.duration_since(t2), first);
        assert_eq!(repair_calls, 1);

        retry.step_with(
            t3,
            true,
            || panic!("open must not run again once succeeded"),
            || {
                repair_calls += 1;
                Err("transient error".into())
            },
        );
        let t4 = retry
            .retry_at()
            .expect("transient repair error should schedule retry");
        assert_eq!(t4.duration_since(t3), first * 2);
        assert_eq!(repair_calls, 2);

        retry.step_with(
            t4,
            true,
            || panic!("open must not run again once succeeded"),
            || {
                repair_calls += 1;
                Ok(false)
            },
        );
        assert_eq!(retry.retry_at(), None);
        assert_eq!(repair_calls, 3);

        // Retries are strictly bounded by MAX_ATTEMPTS.
        let mut bounded = CandidateStartupRetry::new(true);
        let mut now = t0;
        let mut attempts = 0;
        let open_ok = || Ok(());
        bounded.step_with(now, true, open_ok, || {
            attempts += 1;
            Ok(true)
        });
        while let Some(next) = bounded.retry_at() {
            now = next;
            bounded.step_with(
                now,
                true,
                || panic!("open must not run again"),
                || {
                    attempts += 1;
                    Ok(true)
                },
            );
        }
        let max = usize::from(CandidateStartupRetry::MAX_ATTEMPTS);
        assert_eq!(attempts, max + 1);
    }

    fn launch_fence_name() -> &'static str {
        if crate::instance::IS_DEVELOPMENT {
            "cagents-development-ui.lock.update"
        } else {
            "cagents-ui.lock.update"
        }
    }

    fn isolated_admission_command(
        root: &std::path::Path,
        runtime: &std::path::Path,
        test_name: &str,
    ) -> crate::process::CommandSpec {
        let command = fixture_test::retain_env(
            crate::process::CommandSpec::new(std::env::current_exe().unwrap()),
            fixture_test::DELEGATED_ENV,
        );
        let command = fixture_test::private_paths(command, root, runtime).env(
            crate::test_fixture::DARWIN_PUBLICATION_LOCK,
            root.join("publication.lock"),
        );
        fixture_test::exact(command, fixture_test::libtest_name(test_name))
    }

    struct AdmissionTestChild {
        child: Option<std::process::Child>,
        stdout_path: std::path::PathBuf,
        stderr_path: std::path::PathBuf,
    }

    impl AdmissionTestChild {
        fn spawn(spec: &crate::process::CommandSpec, root: &std::path::Path, label: &str) -> Self {
            let stdout_path = root.join(format!("{label}.stdout"));
            let stderr_path = root.join(format!("{label}.stderr"));
            let stdout = fs::File::create(&stdout_path).unwrap();
            let stderr = fs::File::create(&stderr_path).unwrap();
            Self {
                child: Some(
                    spec.to_command()
                        .stdout(stdout)
                        .stderr(stderr)
                        .spawn()
                        .unwrap(),
                ),
                stdout_path,
                stderr_path,
            }
        }

        fn try_wait(&mut self) -> io::Result<Option<std::process::ExitStatus>> {
            self.child.as_mut().expect("child still owned").try_wait()
        }

        fn logs(&self) -> (String, String) {
            let stdout = fs::read_to_string(&self.stdout_path).unwrap_or_default();
            let stderr = fs::read_to_string(&self.stderr_path).unwrap_or_default();
            (stdout, stderr)
        }

        fn wait_passed(mut self, timeout: Duration) {
            let deadline = Instant::now() + timeout;
            loop {
                if let Some(status) = self.try_wait().unwrap() {
                    self.child = None;
                    let (stdout, stderr) = self.logs();
                    assert!(
                        status.success()
                            && stdout
                                .lines()
                                .any(|line| line.starts_with("test result: ok. 1 passed;")),
                        "admission child failed ({status:?}):\n{stdout}\n{stderr}",
                    );
                    return;
                }
                if Instant::now() >= deadline {
                    let (stdout, stderr) = self.logs();
                    panic!(
                        "admission child did not finish within {timeout:?}:\n{stdout}\n{stderr}"
                    );
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
    }

    impl Drop for AdmissionTestChild {
        fn drop(&mut self) {
            if let Some(child) = &mut self.child
                && !matches!(child.try_wait(), Ok(Some(_)))
            {
                crate::process::signal_process_group(child.id(), crate::process::SIGKILL);
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    fn wait_for_marker(
        marker: &std::path::Path,
        child: &mut AdmissionTestChild,
        timeout: Duration,
    ) {
        let deadline = Instant::now() + timeout;
        while !marker.exists() {
            if let Some(status) = child.try_wait().unwrap() {
                child.child = None;
                let (stdout, stderr) = child.logs();
                panic!(
                    "admission child exited before creating {} ({status:?}):\n{stdout}\n{stderr}",
                    marker.display(),
                );
            }
            if Instant::now() >= deadline {
                let (stdout, stderr) = child.logs();
                panic!(
                    "timed out waiting for {}:\n{stdout}\n{stderr}",
                    marker.display(),
                );
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn assert_still_waiting(child: &mut AdmissionTestChild, reason: &str) {
        if let Some(status) = child.try_wait().unwrap() {
            child.child = None;
            let (stdout, stderr) = child.logs();
            panic!("{reason} ({status:?}):\n{stdout}\n{stderr}");
        }
    }

    #[test]
    fn wait_for_daemon_admission_stops_immediately_on_update_error() {
        let mut attempts = 0;
        let error = wait_for_daemon_admission(
            || -> io::Result<()> {
                attempts += 1;
                Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    crate::instance::UpdateInProgress,
                ))
            },
            false,
            SUCCESSOR_PATIENCE,
            || true,
        )
        .unwrap_err();
        assert_eq!(attempts, 1);
        assert!(crate::instance::is_update_in_progress(&error));
    }

    #[test]
    fn prepare_daemon_admission_waits_for_concurrent_admission() {
        const MODE: &str = "CAGENTS_TEST_ADMISSION_RACE_MODE";
        const ROOT: &str = "CAGENTS_TEST_ADMISSION_RACE_ROOT";
        match std::env::var(MODE).as_deref() {
            Ok("holder") => {
                let root = std::path::PathBuf::from(std::env::var_os(ROOT).unwrap());
                let guard = crate::instance::DaemonAdmissionGuard::acquire().unwrap();
                fs::write(root.join("holder-ready"), b"ready").unwrap();
                let deadline = Instant::now() + Duration::from_secs(30);
                while !root.join("holder-release").exists() {
                    assert!(
                        Instant::now() < deadline,
                        "holder did not receive release signal"
                    );
                    thread::sleep(Duration::from_millis(10));
                }
                drop(guard);
                return;
            }
            Ok("waiter") => {
                let root = std::path::PathBuf::from(std::env::var_os(ROOT).unwrap());
                let started = Instant::now();
                fs::write(root.join("waiter-started"), b"started").unwrap();
                // SAFETY: isolated `--test-threads=1` child process has no other threads.
                let admission = unsafe {
                    prepare_daemon_admission(
                        #[cfg(target_os = "macos")]
                        None,
                        Supervision::Wanted,
                    )
                }
                .expect("plain start should wait out a concurrent declared admission");
                let elapsed = started.elapsed();
                assert!(
                    elapsed >= Duration::from_millis(100),
                    "waiter acquired admission before holder released ({elapsed:?})"
                );
                drop(admission);
                return;
            }
            _ => {}
        }

        let dir = fixture_test::root("admission-wait-", &std::env::temp_dir());
        let root = dir.path();
        let runtime = root.join("runtime");
        let test_name = concat!(
            module_path!(),
            "::prepare_daemon_admission_waits_for_concurrent_admission"
        );

        // Concurrent declared admission (another daemon before HostLease or worktree removal).
        let holder_spec = isolated_admission_command(root, &runtime, test_name)
            .env(MODE, "holder")
            .env(ROOT, root);
        let mut holder = AdmissionTestChild::spawn(&holder_spec, root, "holder");
        wait_for_marker(
            &root.join("holder-ready"),
            &mut holder,
            Duration::from_secs(15),
        );

        let waiter_spec = isolated_admission_command(root, &runtime, test_name)
            .env(MODE, "waiter")
            .env(ROOT, root);
        let mut waiter = AdmissionTestChild::spawn(&waiter_spec, root, "waiter-admission");
        wait_for_marker(
            &root.join("waiter-started"),
            &mut waiter,
            Duration::from_secs(15),
        );
        thread::sleep(Duration::from_millis(150));
        assert_still_waiting(
            &mut waiter,
            "plain daemon start exited immediately instead of waiting for concurrent admission",
        );
        fs::write(root.join("holder-release"), b"release").unwrap();
        holder.wait_passed(Duration::from_secs(15));
        waiter.wait_passed(Duration::from_secs(15));

        // Shared launch-fence hold (a starting UI window).
        fs::remove_file(root.join("waiter-started")).unwrap();
        let window_fence = crate::instance::owned_lock(
            &runtime.join(launch_fence_name()),
            libc::LOCK_SH | libc::LOCK_NB,
        )
        .unwrap();
        let mut waiter = AdmissionTestChild::spawn(&waiter_spec, root, "waiter-window");
        wait_for_marker(
            &root.join("waiter-started"),
            &mut waiter,
            Duration::from_secs(15),
        );
        thread::sleep(Duration::from_millis(150));
        assert_still_waiting(
            &mut waiter,
            "plain daemon start exited immediately instead of waiting for shared window fence",
        );
        drop(window_fence);
        waiter.wait_passed(Duration::from_secs(15));
    }

    #[test]
    fn prepare_daemon_admission_fails_immediately_when_update_holds_fence() {
        const MODE: &str = "CAGENTS_TEST_ADMISSION_UPDATE_MODE";
        match std::env::var(MODE).as_deref() {
            Ok("update") => {
                assert!(!crate::instance::admission_may_wait_for_fence());
                let started = Instant::now();
                // SAFETY: isolated `--test-threads=1` child process has no other threads.
                let error = unsafe {
                    prepare_daemon_admission(
                        #[cfg(target_os = "macos")]
                        None,
                        Supervision::Wanted,
                    )
                }
                .err()
                .expect("an undeclared update fence must refuse daemon admission");
                let elapsed = started.elapsed();
                assert!(
                    matches!(
                        &error,
                        HostError::Io(io_error) if io_error.kind() == io::ErrorKind::WouldBlock
                    ),
                    "expected WouldBlock from update fence, got: {error:?}"
                );
                assert!(
                    elapsed < Duration::from_secs(3),
                    "update fence must fail immediately instead of waiting {SUCCESSOR_PATIENCE:?} (elapsed {elapsed:?})"
                );
                return;
            }
            Ok("inherited") => {
                assert!(
                    !crate::instance::admission_may_wait_for_fence(),
                    "inherited launcher fence must never retry a failed upgrade"
                );
                return;
            }
            _ => {}
        }

        let dir = fixture_test::root("admission-update-", &std::env::temp_dir());
        let root = dir.path();
        let runtime = root.join("runtime");
        let test_name = concat!(
            module_path!(),
            "::prepare_daemon_admission_fails_immediately_when_update_holds_fence"
        );
        let command = isolated_admission_command(root, &runtime, test_name).env(MODE, "update");
        // Hold the launch fence exclusively without a declaration lock, as an
        // update or inherited installer fence does.
        let update = crate::instance::owned_lock(
            &runtime.join(launch_fence_name()),
            libc::LOCK_EX | libc::LOCK_NB,
        )
        .unwrap();
        fixture_test::run(&command);
        drop(update);

        // Even with the launch fence free, an inherited launcher fence marker
        // disables admission waiting so a failed SH->EX upgrade never retries.
        let inherited = isolated_admission_command(root, &runtime, test_name)
            .env(MODE, "inherited")
            .env(crate::instance::DAEMON_FENCE_ENV, "198");
        fixture_test::run(&inherited);
    }
}
