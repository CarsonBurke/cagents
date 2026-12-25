use std::{
    path::{Path, PathBuf},
    time::Duration,
};

pub(super) use crate::close_proof::KeptPane;
#[cfg(test)]
use crate::close_proof::{Evidence, prove_not_hosted_with};
use crate::terminal::recovery::{self, RecoveryPlan, refuse_conversation_held_elsewhere};
#[cfg(test)]
pub(super) use crate::terminal::recovery::{admitted, same_recovery_content};
pub(super) use crate::terminal::recovery::{
    adoptable_lineage, conversation_hosted_elsewhere, ensure_admitted, list_terminals_for_source,
    matches_recovery_descendant,
};

mod inventory;
#[cfg(test)]
use crate::upgrade::ensure_no_surviving_process;
use crate::{
    close_proof::{
        CloseProofReply, CloseProofRequest, NOTHING_STARTED, STILL_HOSTED, UNREACHABLE,
        holder_of_kind,
    },
    control::ControlClient,
    model::{HostSessionProof, TerminalSession},
    terminal::{ReadyDaemon, connect_ready_daemon_at, ipc::TerminalDescriptor},
    upgrade::UnreadableProcess,
    workspace_model::views::TerminalRemovalBasis,
};
pub(super) use inventory::{AdmissionGate, RecoveryInventory, sources_including};

pub(super) struct RecoveredTerminal {
    /// An authenticated held terminal may have completed while orphaned. Attach
    /// its final grid and exit status instead of launching its recipe again.
    pub(super) attach_completed: bool,
    /// A verified same-boot cleanup receipt proved this terminal was already
    /// closed, so automatic recovery must offer relaunch instead of spawning.
    pub(super) already_closed: bool,
    pub(super) session: TerminalSession,
    pub(super) expected_host: Option<HostSessionProof>,
    pub(super) recovery_lease: Option<crate::daemon::RecoveryLease>,
    /// The daemon socket this recovery already proved ready, which the
    /// attachment connects to without proving it again. `None` when the
    /// recovery didn't need the daemon.
    pub(super) socket: Option<PathBuf>,
}

/// Discovery is separate from attachment: an existing handle never changes its
/// proof or replays buffered input into the replacement terminal.
pub(super) fn reconcile(
    endpoint: crate::device::DeviceEndpoint,
    session: TerminalSession,
    explicit_retry: bool,
) -> Result<RecoveredTerminal, String> {
    let connect = || {
        connect_ready_daemon_at(endpoint, crate::notifications::Application::Cagents)
            .map_err(|error| error.to_string())
    };
    if session.continuity.live_proof().is_none() {
        return reconcile_without_proof(session, explicit_retry, connect);
    }
    let ReadyDaemon { socket, client } = connect()?;
    let id = session.id;
    reconcile_on(
        session,
        explicit_retry,
        &socket,
        || Leased(Box::new(client)).or_reconnect(&socket),
        Path::new("/proc"),
        holder_of_kind,
    )
    .inspect_err(|error| {
        tracing::warn!(terminal = %id, explicit_retry, %error, "terminal recovery refused");
    })
}

/// Nothing else stops a second provider on a conversation a live terminal holds:
/// the daemon starts whatever it is asked to. A daemon still restoring can't
/// show that no terminal holds it, and refuses the launch a Retry asks for, so
/// both wait for it. A pane opened with no conversation to protect has nothing
/// to ask, so it doesn't start a daemon here.
fn reconcile_without_proof(
    session: TerminalSession,
    explicit_retry: bool,
    daemon: impl FnOnce() -> Result<ReadyDaemon, String>,
) -> Result<RecoveredTerminal, String> {
    let agent = session.agent_resume_recipe().is_some();
    let mut socket = None;
    if explicit_retry || agent {
        let ReadyDaemon {
            socket: ready,
            mut client,
        } = daemon()?;
        ensure_admitted(&mut client)?;
        if agent {
            refuse_conversation_held_elsewhere(&session, &mut client)?;
        }
        socket = Some(ready);
    }
    Ok(RecoveredTerminal {
        attach_completed: false,
        already_closed: false,
        session,
        expected_host: None,
        recovery_lease: None,
        socket,
    })
}

/// Resolve saved-pane ownership at its captured endpoint without starting a
/// daemon, reusing the window's batched read-only recovery inventory under the
/// recovery lease. The caller may attach the result, but must not execute a
/// returned replay plan.
pub(super) fn inspect_saved_with(
    session: TerminalSession,
    socket: &Path,
    inventory: &RecoveryInventory,
    window_sources: &[TerminalSession],
) -> Result<RecoveredTerminal, String> {
    reconcile_batched_on(
        session,
        socket,
        false,
        false,
        inventory,
        window_sources,
        || {
            ControlClient::connect(socket)
                .map(|client| ReadyDaemon {
                    socket: socket.to_owned(),
                    client,
                })
                .map_err(|error| error.to_string())
        },
        Path::new("/proc"),
        holder_of_kind,
    )
}

/// Read-only / attach-only reconciliation for restored agent qualification,
/// sharing the window's batched recovery inventory and control connection.
/// The caller only accepts `TerminalStartMode::Attach(_)`, never spawning.
pub(super) fn reconcile_batched(
    endpoint: crate::device::DeviceEndpoint,
    session: TerminalSession,
    inventory: &RecoveryInventory,
    window_sources: &[TerminalSession],
) -> Result<RecoveredTerminal, String> {
    let connect = || {
        connect_ready_daemon_at(endpoint, crate::notifications::Application::Cagents)
            .map_err(|error| error.to_string())
    };
    if session.continuity.live_proof().is_none() {
        let agent = session.agent_resume_recipe().is_some();
        let mut socket = None;
        if agent {
            let resolved = endpoint.socket_path().map_err(|error| error.to_string())?;
            let sources = sources_including(window_sources, &session);
            let snapshot = inventory.admitted_snapshot(
                &resolved,
                None,
                true,
                AdmissionGate::StartupState,
                &sources,
                false,
                connect,
            )?;
            if conversation_hosted_elsewhere(&session, &snapshot.proof, &snapshot.terminals) {
                return Err(
                    "the saved agent conversation is already hosted by another terminal; preserving the live session"
                        .into(),
                );
            }
            socket = Some(snapshot.socket);
        }
        return Ok(RecoveredTerminal {
            attach_completed: false,
            already_closed: false,
            session,
            expected_host: None,
            recovery_lease: None,
            socket,
        });
    }
    let socket = endpoint.socket_path().map_err(|error| error.to_string())?;
    let id = session.id;
    reconcile_batched_on(
        session,
        &socket,
        true,
        true,
        inventory,
        window_sources,
        connect,
        Path::new("/proc"),
        holder_of_kind,
    )
    .inspect_err(|error| {
        tracing::warn!(terminal = %id, explicit_retry = false, %error, "terminal recovery refused");
    })
}

/// Runs read-only recovery discovery under the recovery lease using the
/// window's batched inventory. When `confirm_absence_on_miss` is true, an
/// omission (`RecoveryPlan::Relaunch`) is never accepted from a pre-admission
/// snapshot: it confirms `StartupState::Ready`, refreshes the post-admission
/// inventory, and re-inspects so a pane omitted while the daemon was still
/// restoring cannot be marked absent prematurely.
#[allow(clippy::too_many_arguments)]
pub(super) fn reconcile_batched_on(
    session: TerminalSession,
    socket: &Path,
    require_ready_daemon: bool,
    confirm_absence_on_miss: bool,
    inventory: &RecoveryInventory,
    window_sources: &[TerminalSession],
    connect: impl Fn() -> Result<ReadyDaemon, String>,
    proc_root: &Path,
    holder: impl Fn(
        crate::model::TerminalId,
        crate::daemon::holder_registry::Kind,
    ) -> Result<Option<i32>, String>,
) -> Result<RecoveredTerminal, String> {
    let expected = recovery::require_live_proof(&session)?;
    let sources = sources_including(window_sources, &session);
    let recovery_lease = Some(
        crate::daemon::RecoveryLease::acquire(socket, Duration::from_secs(5))
            .map_err(|error| format!("cannot serialize terminal recovery: {error}"))?,
    );
    let mut snapshot =
        inventory.snapshot_for_sources(socket, require_ready_daemon, &sources, true, &connect)?;
    if confirm_absence_on_miss
        && recovery::live_on_original_host(&session, &snapshot.proof, &snapshot.terminals).is_none()
        && matches!(
            adoptable_lineage(&session, &expected, &snapshot.proof, &snapshot.terminals),
            Ok(None)
        )
    {
        snapshot = inventory.admitted_snapshot(
            socket,
            Some(&snapshot.proof),
            require_ready_daemon,
            AdmissionGate::StartupState,
            &sources,
            true,
            &connect,
        )?;
    }
    let mut adapter = inventory::SnapshotInventory {
        snapshot,
        inventory,
        sources: &sources,
        require_ready_daemon,
        connect: &connect,
    };
    let plan = recovery::inspect(&session, false, socket, &mut adapter, proc_root, holder)?;
    Ok(resolve_plan(&session, plan, recovery_lease, socket))
}

/// The connection a recovery reads once it holds the recovery lease.
struct Leased(Box<ControlClient>);

impl Leased {
    /// Keeps a connection made before the lease, which can wait out another
    /// recovery for seconds, only while it is quiet: a daemon that shut down
    /// or crashed meanwhile has said so or closed it. A replacement daemon is
    /// read through a new connection, under its own proof, as a recovery
    /// that connected after the lease would read it.
    fn or_reconnect(self, socket: &Path) -> Result<Self, String> {
        if self.0.is_quiet() {
            return Ok(self);
        }
        ControlClient::connect(socket)
            .map(|client| Self(Box::new(client)))
            .map_err(|error| error.to_string())
    }

    fn client_mut(&mut self) -> &mut ControlClient {
        &mut self.0
    }
}

/// An inventory taken during retained startup can be partial, so it can attach
/// to what it lists but can't show that a terminal is gone. Admission readiness
/// comes first, and the inventory that proves absence is read after it.
pub(super) fn inventory_proving_absence<C>(
    session: &TerminalSession,
    client: &mut C,
    list: impl Fn(&mut C) -> Result<Vec<TerminalDescriptor>, String>,
    ready: impl Fn(&mut C) -> Result<(), String>,
) -> Result<Vec<TerminalDescriptor>, String> {
    let terminals = list(client)?;
    if terminals
        .iter()
        .any(|hosted| hosted.session.id == session.id)
    {
        return Ok(terminals);
    }
    ready(client)?;
    list(client)
}

pub(super) fn list_terminals(
    client: &mut ControlClient,
) -> Result<Vec<TerminalDescriptor>, String> {
    client.list().map_err(|error| error.to_string())
}

/// What a shared pane attaches to: its terminal if the daemon hosts it, or can
/// reconnect it as the console of an agent it holds, and otherwise what Retry
/// will find, once an absence can be shown.
pub(super) fn hosted_proving_absence(
    session: &TerminalSession,
    client: &mut ControlClient,
) -> Result<TerminalDescriptor, String> {
    let terminals = inventory_proving_absence(session, client, list_terminals, |client| {
        ensure_admitted(client)?;
        recovery::reconnect_held(client, session)
    })?;
    let proof = client.proof().clone();
    Ok(hosted_or_missing(session, &proof, terminals)?)
}

/// A shared pane attaches only to what the daemon hosts. When it hosts nothing
/// under this identity, the error says what Retry will find.
pub(super) fn hosted_or_missing(
    session: &TerminalSession,
    proof: &HostSessionProof,
    mut terminals: Vec<TerminalDescriptor>,
) -> Result<TerminalDescriptor, &'static str> {
    match terminals
        .iter()
        .position(|hosted| hosted.session.id == session.id)
    {
        Some(index) => Ok(terminals.swap_remove(index)),
        None => Err(super::terminal_failure::missing_terminal_message(
            session, proof, &terminals,
        )),
    }
}

/// [`reconcile_on`] over a fresh connection to `socket`.
#[cfg(test)]
fn reconcile_with(
    session: TerminalSession,
    explicit_retry: bool,
    socket: &Path,
    proc_root: &Path,
    holder: impl Fn(
        crate::model::TerminalId,
        crate::daemon::holder_registry::Kind,
    ) -> Result<Option<i32>, String>,
) -> Result<RecoveredTerminal, String> {
    reconcile_on(
        session,
        explicit_retry,
        socket,
        || {
            ControlClient::connect(socket)
                .map(|client| Leased(Box::new(client)))
                .map_err(|error| error.to_string())
        },
        proc_root,
        holder,
    )
}

/// Hold the daemon’s recovery lease from discovery through attachment.
fn reconcile_on(
    session: TerminalSession,
    explicit_retry: bool,
    socket: &Path,
    connect: impl FnOnce() -> Result<Leased, String>,
    proc_root: &Path,
    holder: impl Fn(
        crate::model::TerminalId,
        crate::daemon::holder_registry::Kind,
    ) -> Result<Option<i32>, String>,
) -> Result<RecoveredTerminal, String> {
    recovery::require_live_proof(&session)?;
    // Hold one runtime-wide lease from fresh discovery through successful attachment.
    // A second card or UI must observe the first recovery's newly hosted conversation.
    let recovery_lease = Some(
        crate::daemon::RecoveryLease::acquire(socket, Duration::from_secs(5))
            .map_err(|error| format!("cannot serialize terminal recovery: {error}"))?,
    );
    let mut client = connect()?;
    let client = client.client_mut();
    let plan = recovery::inspect(&session, explicit_retry, socket, client, proc_root, holder)?;
    Ok(resolve_plan(&session, plan, recovery_lease, socket))
}

fn resolve_plan(
    source: &TerminalSession,
    plan: RecoveryPlan,
    recovery_lease: Option<crate::daemon::RecoveryLease>,
    socket: &Path,
) -> RecoveredTerminal {
    let (session, host, attach_completed, already_closed) = match plan {
        RecoveryPlan::Attach {
            session,
            host,
            completed,
        } => (*session, host, completed, false),
        RecoveryPlan::Relaunch { id, recipe, host } => {
            let transcript = super::transcript_path_for(&recipe, id);
            let session = recovery::replacement_session(source, id, recipe, transcript);
            (session, host, false, false)
        }
        RecoveryPlan::AlreadyClosed { host } => {
            let mut session = source.clone();
            session.continuity = crate::model::TerminalContinuity::RelaunchAvailable {
                recipe: source.launch.clone(),
                last_exit: None,
            };
            (session, host, false, true)
        }
    };
    RecoveredTerminal {
        attach_completed,
        already_closed,
        session,
        expected_host: Some(host),
        recovery_lease,
        socket: Some(socket.to_owned()),
    }
}

/// Decides whether Close may retire a saved pane whose terminal is gone, without
/// starting or attaching to anything. `Err` is the reason to show the person,
/// and always means the pane stays: unknown is not dead. `leave` names the
/// unreadable processes the person chose to close the pane beside; they are
/// passed over, never signaled, and anything else still keeps the pane.
///
/// It stops nothing either, with one exception: a pane that is an open agent's
/// own conversation, which the daemon no longer hosts, is closed with that
/// agent as the conversation's own Close would, and only once every check has
/// let the pane go.
///
/// Ask the terminal's daemon for the proof, where it can confirm its exact
/// hosted providers alongside the recovery lease and process table.
pub(super) fn prove_not_hosted_for(
    endpoint: super::device_keys::PaneEndpoint,
    session: &TerminalSession,
    leave: &[UnreadableProcess],
    authority: &super::shared_views::TerminalCleanupAuthority,
) -> Result<super::shared_views::TerminalRemovalReceipt, KeptPane> {
    // The proof goes to the window's primary device's service, so only that
    // device's terminals can be proved gone.
    match endpoint {
        Ok(endpoint) if endpoint == crate::device::registry().primary() => {}
        Ok(_) => return Err(OTHER_DEVICE_PROOF.into()),
        Err(unavailable) => return Err(unavailable.to_string().into()),
    }
    prove_removal_with(
        session,
        leave,
        authority,
        crate::agent_execution::Authority::from_environment()
            .token()
            .is_some(),
        |request| crate::device_service::prove_terminal_gone(request).map_err(KeptPane::from),
    )
}

/// [`prove_not_hosted_for`], except that a pane kept only for its own agent,
/// which runs on without its console, closes with that agent once the person
/// agreed to end what the pane runs (`allow_active`).
pub(super) fn prove_gone_or_end_held_agent(
    endpoint: super::device_keys::PaneEndpoint,
    session: &TerminalSession,
    leave: &[UnreadableProcess],
    authority: &super::shared_views::TerminalCleanupAuthority,
    allow_active: bool,
) -> Result<super::shared_views::TerminalRemovalReceipt, KeptPane> {
    match prove_not_hosted_for(endpoint, session, leave, authority) {
        Err(kept)
            if allow_active
                && leave.is_empty()
                && crate::close_proof::kept_for_held_agent(&kept) =>
        {
            end_held_agent(session, authority)
        }
        proved => proved,
    }
}

/// Closes the agent whose own conversation this pane is. The daemon checks
/// that it is still that conversation, and stops only its helper.
fn end_held_agent(
    session: &TerminalSession,
    authority: &super::shared_views::TerminalCleanupAuthority,
) -> Result<super::shared_views::TerminalRemovalReceipt, KeptPane> {
    let socket =
        crate::terminal::existing_daemon_socket_path().map_err(|_| KeptPane::from(UNREACHABLE))?;
    let mut client = ControlClient::connect(&socket).map_err(|_| KeptPane::from(UNREACHABLE))?;
    let basis = authority
        .read_basis(&mut client, session)
        .map_err(|_| KeptPane::from(STILL_HOSTED))?;
    let chats = client
        .list_chats()
        .map_err(|_| KeptPane::from(UNREACHABLE))?;
    let (_, agents) = client
        .read_workspace_agents()
        .map_err(|_| KeptPane::from(UNREACHABLE))?;
    let conversation = agents
        .iter()
        .filter(|agent| !agent.closed)
        .find_map(|agent| crate::close_proof::lost_conversation_of_pane(agent, session.id, &chats))
        .cloned()
        .ok_or_else(|| KeptPane::from(STILL_HOSTED))?;
    finish_terminal_close_proof(
        session,
        authority,
        CloseProofReply::Retained {
            basis,
            conversation: Box::new(conversation),
        },
    )
    .map(|basis| authority.receipt(basis))
}

/// Why a pane on another device stays open when its terminal looks gone.
pub(super) const OTHER_DEVICE_PROOF: &str = "This window can't yet confirm that a terminal on another computer has ended, so its pane stays open.";

/// Where a terminal this window can never prove gone, by why it was kept:
/// on another computer, or here, in a window that can't check it. `None`
/// for a terminal the window could prove gone another time.
pub(super) fn never_provable_here(kept: &KeptPane) -> Option<Unprovable> {
    match kept.reason.as_str() {
        CANT_PROVE_HERE => Some(Unprovable::Here),
        OTHER_DEVICE_PROOF => Some(Unprovable::OnAnotherComputer),
        _ => None,
    }
}

/// Where the terminal a window can never prove gone runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unprovable {
    /// On this computer, which a session's own window can't check.
    Here,
    /// On another computer, whose terminals the window can't prove gone yet.
    OnAnotherComputer,
}

/// A retained conversation is retired by a separate, checked request only
/// when the proof reached the window and named the original terminal.
fn finish_terminal_close_proof(
    session: &TerminalSession,
    authority: &super::shared_views::TerminalCleanupAuthority,
    reply: CloseProofReply,
) -> Result<TerminalRemovalBasis, KeptPane> {
    use crate::close_proof::{RetainedCloseRequest, lost_agent_refusal};
    let (basis, conversation) = match reply {
        CloseProofReply::Proven(basis) => return Ok(basis),
        CloseProofReply::Kept(kept) => return Err(kept),
        CloseProofReply::Retained {
            basis,
            conversation,
        } => (basis, conversation),
    };
    if conversation.id != session.id
        || !matches!(basis, TerminalRemovalBasis::Absent { .. })
        || !authority.permits_resolved(&basis)
    {
        return Err(STILL_HOSTED.into());
    }
    crate::device_service::close_retained_terminal(RetainedCloseRequest {
        source: session.clone(),
        authority: authority.clone(),
        basis: basis.clone(),
        conversation,
    })
    .map_err(|reason| KeptPane::from(lost_agent_refusal(&reason)))?;
    Ok(basis)
}

/// Why a session's own window can't prove a terminal gone. Nothing it
/// tries later changes that, so a close that meets it keeps the pane rather
/// than owe a release it could never make.
pub(super) const CANT_PROVE_HERE: &str = "This window can't check whether the terminal is still running, so the pane was kept. Close it from a local Cagents window.";

fn prove_removal_with(
    session: &TerminalSession,
    leave: &[UnreadableProcess],
    authority: &super::shared_views::TerminalCleanupAuthority,
    agent_scoped: bool,
    prove: impl FnOnce(CloseProofRequest) -> Result<CloseProofReply, KeptPane>,
) -> Result<super::shared_views::TerminalRemovalReceipt, KeptPane> {
    // A session's window of its own reads neither the lease nor the processes
    // behind it as the person would, and the daemon refuses it the proof.
    if agent_scoped {
        return Err(CANT_PROVE_HERE.into());
    }
    let reply = prove(CloseProofRequest {
        session: session.clone(),
        leave: leave.to_vec(),
        authority: authority.clone(),
    })?;
    let basis = finish_terminal_close_proof(session, authority, reply)?;
    if !matches!(basis, TerminalRemovalBasis::Absent { .. }) || !authority.permits_resolved(&basis)
    {
        return Err(STILL_HOSTED.into());
    }
    Ok(authority.receipt(basis))
}

#[cfg(test)]
fn prove_not_hosted_at(
    session: &TerminalSession,
    socket: &Path,
    proc_root: &Path,
    holder: impl FnOnce(crate::model::TerminalId) -> Result<Option<i32>, String>,
    leave: &[UnreadableProcess],
) -> Result<(), KeptPane> {
    prove_not_hosted_with(
        session,
        Evidence {
            socket,
            proc_root,
            holder,
            lease_wait: TEST_LEASE_WAIT,
            hosted_native: &|_, _| false,
        },
        leave,
        |_| Ok(()),
    )
    .map(|_| ())
}

/// Long enough for a test's contender to be seen, short enough not to wait.
#[cfg(test)]
const TEST_LEASE_WAIT: Duration = Duration::from_millis(50);

/// A refusal written for the reader. Any other start error is a raw backend
/// string, which a failed pane doesn't show or copy.
pub(super) fn is_retry_refusal(error: &str) -> bool {
    error.contains(NOTHING_STARTED)
}

#[cfg(test)]
mod tests;
