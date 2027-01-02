//! Terminal launch planning, continuity transitions, daemon attachment, and
//! device recovery helpers decoupled from the `Cagents` application state.

use std::path::PathBuf;
use std::time::Duration;

use cagents_terminal_client::{HostedTerminalHandle, TerminalSurface};

use crate::model::{
    CardId, CardKind, CardState, HostSessionProof, LaunchRecipe, TerminalContinuity, TerminalExit,
    TerminalId, TerminalSession,
};
use crate::terminal::TerminalConfig;

use super::{
    chat_ui, daemon_recovery, saved_terminal, terminal_failure, terminal_save, unix_millis,
    workspace_model_sync,
};

pub(super) const SHARED_TERMINAL_DISCONNECTED: &str =
    "This terminal isn't connected. Press Try again or Close on its pane.";

#[derive(Debug, PartialEq, Eq)]
pub(super) enum TerminalStartMode {
    Attach(HostSessionProof),
    AttachRecovered {
        proof: HostSessionProof,
        worker: uuid::Uuid,
        started_here: bool,
    },
    Spawn(LaunchRecipe),
    /// A verified same-boot cleanup receipt proved this terminal already
    /// closed, so automatic recovery offers relaunch without spawning.
    AlreadyClosed,
}

/// Where a terminal start finds the terminal it attaches, or makes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TerminalStartRoute {
    /// The exact terminal a shared view's daemon hosts, or the reserved save
    /// that creates it.
    Shared,
    /// The selected device recovers its own saved terminal: its daemon
    /// checks the loss under its recovery lease and, for a shared pane's
    /// Retry, launches the replacement from the pane's captured source.
    Device,
    /// Reconciled from here. A shared pane's Retry of an ended terminal
    /// launches the replacement through the capture-checked shared spawn on
    /// the daemon this window uses, which on a device is the device's.
    Reconcile,
}

pub(super) struct TerminalStartPlan {
    pub(super) route: TerminalStartRoute,
    pub(super) terminal: TerminalId,
    pub(super) retry_source: Option<crate::workspace_model::views::CapturedTerminalSource>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalStartIntent {
    Background,
    Open,
    Retry,
}

#[derive(Debug, Clone)]
pub struct StartedTerminal {
    pub(super) handle: TerminalSurface,
    pub(super) session: TerminalSession,
    pub(super) spawned: bool,
    pub(super) save_failure: Option<terminal_save::Failure>,
}

#[derive(Debug, Clone)]
pub enum RestoredAgentAttachment {
    Attached(Box<StartedTerminal>),
    Absent(Box<TerminalSession>),
    /// A daemon that has finished restoring doesn't host this terminal.
    Unhosted {
        source: Box<TerminalSession>,
        reason: &'static str,
    },
}

impl RestoredAgentAttachment {
    pub(super) fn attached(started: StartedTerminal) -> Self {
        Self::Attached(Box::new(started))
    }

    pub(super) fn from_attempt(result: Result<Self, RestoredAttachError>) -> Result<Self, String> {
        match result {
            Ok(outcome) => Ok(outcome),
            Err(RestoredAttachError::Retryable(reason)) => Err(reason),
            Err(RestoredAttachError::Unhosted { source, reason }) => {
                Ok(Self::Unhosted { source, reason })
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum RestoredAttachError {
    Retryable(String),
    /// The daemon was ready and a fresh inventory ruled out an attachment.
    Unhosted {
        source: Box<TerminalSession>,
        reason: &'static str,
    },
}

impl RestoredAttachError {
    pub(super) fn missing(source: &TerminalSession, reason: &'static str) -> Self {
        match reason {
            terminal_failure::TERMINAL_NOT_HOSTED
            | terminal_failure::TERMINAL_RETIRED
            | terminal_failure::TERMINAL_DAEMON_RESTARTED => Self::Unhosted {
                source: Box::new(source.clone()),
                reason,
            },
            // The registry can still retarget a pane whose work is elsewhere.
            _ => Self::Retryable(reason.into()),
        }
    }

    pub(super) fn into_reason(self) -> String {
        match self {
            Self::Retryable(reason) => reason,
            Self::Unhosted { reason, .. } => reason.into(),
        }
    }
}

impl From<String> for RestoredAttachError {
    fn from(reason: String) -> Self {
        Self::Retryable(reason)
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct TerminalWakeup {
    pub(super) card: CardId,
    pub(super) generation: u64,
}

/// Whether `launch` runs an install, a clone or a sign-in to GitHub of
/// cagents' own, which nobody wants a second of and which must not run again
/// unasked.
pub(super) fn runs_errand(launch: &LaunchRecipe) -> bool {
    crate::account::install::installs(launch).is_some()
        || crate::github_sign_in::signs_in(launch)
        || crate::clone_recipe::folder(launch).is_some()
}

/// A terminal that has never run, under a new identity, waiting to launch `launch`.
pub(crate) fn fresh_terminal_session(launch: LaunchRecipe) -> TerminalSession {
    terminal_session_with_id(launch, TerminalId::new())
}

pub(super) fn terminal_session_with_id(launch: LaunchRecipe, id: TerminalId) -> TerminalSession {
    TerminalSession {
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        id,
        transcript_path: transcript_path_for(&launch, id),
        launch: launch.clone(),
        resume_hint: None,
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe: launch,
            last_exit: None,
        },
    }
}

pub(super) fn terminal_transcript_path(id: TerminalId) -> Option<PathBuf> {
    if crate::device::is_remote() {
        return None;
    }
    crate::terminal::transcript_path(id)
}

pub(super) fn terminal_exit(exit_code: u32, signal: Option<&str>) -> TerminalExit {
    TerminalExit {
        // A signalled end has no meaningful status of its own: the shell's
        // 128+n convention would otherwise read as a plain exit code.
        code: signal
            .is_none()
            .then(|| i32::try_from(exit_code).ok())
            .flatten(),
        signal: signal.map(str::to_owned),
        occurred_at_unix_ms: unix_millis(),
    }
}

pub(super) fn transition_terminal_to_relaunchable(
    session: &mut TerminalSession,
    last_exit: TerminalExit,
) {
    session.continuity = TerminalContinuity::RelaunchAvailable {
        recipe: session.launch.clone(),
        last_exit: Some(last_exit),
    };
}

pub(super) fn terminal_continuity(state: Option<&CardState>) -> Option<&TerminalContinuity> {
    match state.map(|state| &state.kind) {
        Some(CardKind::Terminal(session)) => Some(&session.continuity),
        _ => None,
    }
}

/// What relaunching a terminal starts in its place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Relaunch {
    /// The agent's exact saved conversation.
    Resume,
    /// The agent's conversation picker, since the conversation its command
    /// names may be one it has since left.
    Picker(crate::agent::Provider),
    /// The saved command, from the beginning.
    Rerun,
}

/// The command that relaunches a terminal, given the one it saved. An exact
/// conversation resumes. A saved command reruns, unless observation couldn't
/// confirm the conversation it, or the agent observed inside it, names, as
/// after `/clear`: rerunning it could reopen the conversation the agent left.
/// Then the relaunch follows recovery's plan, the agent's picker, and refuses
/// when there is none.
pub(super) fn terminal_relaunch(
    session: &TerminalSession,
    saved: &LaunchRecipe,
) -> Result<(LaunchRecipe, Relaunch), String> {
    if let Some(recipe) = session.agent_resume_recipe() {
        return Ok((recipe, Relaunch::Resume));
    }
    if !session.resume_hint.as_deref().is_some_and(|hint| {
        crate::model::agent_recovery::reopens_unconfirmed_conversation(hint, saved)
    }) {
        return Ok((saved.clone(), Relaunch::Rerun));
    }
    match crate::upgrade::recovery_plan(session) {
        Ok((recipe, crate::upgrade::RecoveryKind::Picker)) => {
            let provider = crate::agent::Provider::recognize_launch(&recipe)
                .ok_or_else(|| terminal_failure::RETRY_UNAVAILABLE.to_owned())?;
            Ok((recipe, Relaunch::Picker(provider)))
        }
        // A shell cagents made, which the agent ran inside.
        Ok((recipe, crate::upgrade::RecoveryKind::Shell)) => Ok((recipe, Relaunch::Rerun)),
        Ok((recipe, crate::upgrade::RecoveryKind::Exact)) => Ok((recipe, Relaunch::Resume)),
        Err(_) => Err(terminal_failure::RETRY_UNAVAILABLE.into()),
    }
}

pub(super) fn terminal_relaunch_recipe(
    session: &TerminalSession,
    saved: &LaunchRecipe,
) -> Result<LaunchRecipe, String> {
    terminal_relaunch(session, saved).map(|(recipe, _)| recipe)
}

/// What bringing back a closed terminal's agent starts: its own conversation,
/// or its picker when cagents can't tell which that was. `None` when the
/// terminal ran no agent, or one with neither. Its command, run again, would
/// begin another conversation.
pub(super) fn reopened_agent(session: &TerminalSession) -> Option<(LaunchRecipe, Option<String>)> {
    match crate::upgrade::recovery_plan(session).ok()? {
        (recipe, crate::upgrade::RecoveryKind::Exact) => {
            Some((recipe, session.resume_hint.clone()))
        }
        (recipe, crate::upgrade::RecoveryKind::Picker) => Some((recipe, None)),
        (_, crate::upgrade::RecoveryKind::Shell) => None,
    }
}

/// What relaunching this terminal starts, or why it starts nothing.
pub(crate) fn terminal_relaunch_plan(session: &TerminalSession) -> Result<Relaunch, String> {
    runs_again(session)?;
    terminal_relaunch(session, &saved_relaunch(session).0).map(|(_, relaunch)| relaunch)
}

/// A worktree's setup commands run once from cagents, whatever became of
/// them: the daemon refuses their saved recipe after that.
fn runs_again(session: &TerminalSession) -> Result<(), String> {
    if crate::upgrade::is_worktree_setup_recipe(&session.launch) {
        return Err(terminal_failure::SETUP_RUNS_ONCE.into());
    }
    Ok(())
}

/// The command a relaunch falls back to, and the last exit it carries.
pub(super) fn saved_relaunch(session: &TerminalSession) -> (LaunchRecipe, Option<TerminalExit>) {
    match &session.continuity {
        TerminalContinuity::RelaunchAvailable { recipe, last_exit } => {
            (recipe.clone(), last_exit.clone())
        }
        TerminalContinuity::Exited { last_exit } => {
            (session.launch.clone(), Some(last_exit.clone()))
        }
        TerminalContinuity::Live { .. }
        | TerminalContinuity::DetachedSameBoot { .. }
        | TerminalContinuity::Failed { .. } => (session.launch.clone(), None),
    }
}

pub(super) fn fresh_terminal_relaunch(
    session: &TerminalSession,
) -> Result<TerminalSession, String> {
    runs_again(session)?;
    let (recipe, last_exit) = saved_relaunch(session);
    let resume_recipe = session.agent_resume_recipe();
    let resume_hint = resume_recipe
        .as_ref()
        .and_then(|_| session.resume_hint.clone());
    let recipe = terminal_relaunch_recipe(session, &recipe)?;
    let id = TerminalId::new();
    Ok(TerminalSession {
        owned_codex_listener: None,
        recovery_origin: Some(session.recovery_origin.unwrap_or(session.id)),
        predecessor: Some(session.id),
        id,
        launch: recipe.clone(),
        transcript_path: transcript_path_for(&recipe, id),
        resume_hint,
        continuity: TerminalContinuity::RelaunchAvailable { recipe, last_exit },
    })
}

/// Where a new, relaunched or duplicated terminal records its output, if it
/// may (see [`crate::terminal::records_output`]).
pub(super) fn transcript_path_for(recipe: &LaunchRecipe, id: TerminalId) -> Option<PathBuf> {
    crate::terminal::records_output(recipe)
        .then(|| terminal_transcript_path(id))
        .flatten()
}

/// An initial recovered pane can only subscribe to an exact issued owner.
/// Its captured endpoint remains read-only after the startup gate finishes.
pub(super) fn attach_initial_terminal(
    endpoint: crate::device::DeviceEndpoint,
    card: CardId,
    source: TerminalSession,
    sender: async_channel::Sender<TerminalWakeup>,
) -> Result<StartedTerminal, RestoredAttachError> {
    let socket = endpoint
        .existing_socket_path()
        .map_err(|error| error.to_string())?;
    let client =
        crate::control::ControlClient::connect(&socket).map_err(|error| error.to_string())?;
    attach_initial_terminal_over(card, source, sender, socket, client)
}

/// [`attach_initial_terminal`] using the window's batched read-only recovery
/// inventory so restoring many initial panes shares one control connection and
/// one paged inventory read.
pub(super) fn attach_initial_terminal_batched(
    endpoint: crate::device::DeviceEndpoint,
    card: CardId,
    source: TerminalSession,
    sender: async_channel::Sender<TerminalWakeup>,
    inventory: &daemon_recovery::RecoveryInventory,
    window_sources: &[TerminalSession],
) -> Result<StartedTerminal, RestoredAttachError> {
    let socket = endpoint
        .existing_socket_path()
        .map_err(|error| error.to_string())?;
    let (session, proof) =
        initial_terminal_from_inventory(&source, &socket, inventory, window_sources)?;
    saved_terminal::attach_existing(
        card,
        daemon_recovery::RecoveredTerminal {
            session,
            expected_host: Some(proof.clone()),
            attach_completed: false,
            already_closed: false,
            recovery_lease: None,
            socket: Some(socket.clone()),
        },
        socket,
        proof,
        sender,
    )
    .map_err(RestoredAttachError::from)
}

/// [`initial_terminal_proving_absence`] backed by the window's batched
/// [`daemon_recovery::RecoveryInventory`].
pub(super) fn initial_terminal_from_inventory(
    source: &TerminalSession,
    socket: &std::path::Path,
    inventory: &daemon_recovery::RecoveryInventory,
    window_sources: &[TerminalSession],
) -> Result<(TerminalSession, HostSessionProof), RestoredAttachError> {
    let sources = daemon_recovery::sources_including(window_sources, source);
    let connect = || {
        crate::control::ControlClient::connect(socket)
            .map(|client| crate::terminal::ReadyDaemon {
                socket: socket.to_owned(),
                client,
            })
            .map_err(|error| error.to_string())
    };
    let initial = inventory.snapshot_for_sources(socket, false, &sources, true, connect)?;
    if let Some(session) = initial_terminal_attachment(source, &initial.terminals, &initial.proof)?
    {
        return Ok((session, initial.proof));
    }
    let refreshed = inventory.admitted_snapshot(
        socket,
        None,
        false,
        daemon_recovery::AdmissionGate::StartupState,
        &sources,
        true,
        connect,
    )?;
    let session = initial_terminal_or_missing(source, &refreshed.terminals, &refreshed.proof)?;
    Ok((session, refreshed.proof))
}

/// [`attach_initial_terminal`], over a daemon it already reached.
pub(super) fn attach_initial_terminal_over(
    card: CardId,
    source: TerminalSession,
    sender: async_channel::Sender<TerminalWakeup>,
    socket: PathBuf,
    mut client: crate::control::ControlClient,
) -> Result<StartedTerminal, RestoredAttachError> {
    let proof = client.proof().clone();
    let session = initial_terminal_from_daemon(&source, &mut client)?;
    saved_terminal::attach_existing(
        card,
        daemon_recovery::RecoveredTerminal {
            session,
            expected_host: Some(proof.clone()),
            attach_completed: false,
            already_closed: false,
            recovery_lease: None,
            socket: Some(socket.clone()),
        },
        socket,
        proof,
        sender,
    )
    .map_err(RestoredAttachError::from)
}

/// [`initial_terminal_proving_absence`], asked of a connected daemon.
pub(super) fn initial_terminal_from_daemon(
    source: &TerminalSession,
    client: &mut crate::control::ControlClient,
) -> Result<TerminalSession, RestoredAttachError> {
    let proof = client.proof().clone();
    initial_terminal_proving_absence(
        source,
        &proof,
        client,
        |client| daemon_recovery::list_terminals_for_source(client, source),
        daemon_recovery::ensure_admitted,
    )
}

/// The terminal an initial pane attaches to. A listing taken while the daemon
/// is still restoring can be partial, so it can attach to what it lists but
/// can't show that a terminal is gone: absence is read again after admission
/// readiness, as a shared pane's open does.
pub(super) fn initial_terminal_proving_absence<C>(
    source: &TerminalSession,
    proof: &HostSessionProof,
    client: &mut C,
    list: impl Fn(&mut C) -> Result<Vec<crate::terminal::ipc::TerminalDescriptor>, String>,
    ready: impl Fn(&mut C) -> Result<(), String>,
) -> Result<TerminalSession, RestoredAttachError> {
    if let Some(session) = initial_terminal_attachment(source, &list(client)?, proof)? {
        return Ok(session);
    }
    ready(client)?;
    initial_terminal_or_missing(source, &list(client)?, proof)
}

/// When its daemon no longer lists an initial pane's terminal, the pane is
/// kept and the error says what Retry will find.
pub(super) fn initial_terminal_or_missing(
    source: &TerminalSession,
    terminals: &[crate::terminal::ipc::TerminalDescriptor],
    proof: &HostSessionProof,
) -> Result<TerminalSession, RestoredAttachError> {
    initial_terminal_attachment(source, terminals, proof)?.ok_or_else(|| {
        RestoredAttachError::missing(
            source,
            terminal_failure::missing_terminal_message(source, proof, terminals),
        )
    })
}

pub(super) fn initial_terminal_attachment(
    source: &TerminalSession,
    terminals: &[crate::terminal::ipc::TerminalDescriptor],
    proof: &HostSessionProof,
) -> Result<Option<TerminalSession>, String> {
    if terminals
        .iter()
        .any(|terminal| terminal.session.id == source.id)
    {
        return saved_terminal::attachment(source, terminals, proof);
    }
    let mut issued = terminals.iter().filter(|terminal| {
        terminal.upgrade_sources.contains(source)
            || terminal
                .upgrade_relaunches
                .iter()
                .any(|relaunch| relaunch.source == *source)
    });
    let Some(terminal) = issued.next() else {
        return Ok(None);
    };
    if issued.next().is_some()
        || !proof.is_complete()
        || !terminal.session.continuity.can_resume_live(proof)
    {
        return Err("cagents can't confirm which terminal belongs to this pane".into());
    }
    Ok(Some(terminal.session.clone()))
}

/// Another client may own a shared terminal's recovery, so a shared pane only
/// attaches the exact session its daemon hosts, under that daemon's proof.
/// `socket` is that daemon's, already proven ready.
pub(super) fn shared_terminal_attachment(
    hosted: TerminalSession,
    proof: HostSessionProof,
    socket: std::path::PathBuf,
) -> (daemon_recovery::RecoveredTerminal, TerminalStartMode) {
    (
        daemon_recovery::RecoveredTerminal {
            session: hosted,
            expected_host: Some(proof.clone()),
            attach_completed: false,
            already_closed: false,
            recovery_lease: None,
            socket: Some(socket),
        },
        TerminalStartMode::Attach(proof),
    )
}

/// What a restored agent row attaches, or `None` when only a launch could
/// bring it back. `connect` reaches the daemon a shared pane is hosted by.
#[cfg(test)]
pub(super) fn restored_attachment(
    endpoint: crate::device::DeviceEndpoint,
    shared: bool,
    session: TerminalSession,
    connect: impl FnOnce() -> Result<crate::terminal::ReadyDaemon, String>,
) -> Result<Option<(daemon_recovery::RecoveredTerminal, TerminalStartMode)>, RestoredAttachError> {
    let (recovered, mode) = if shared {
        hosted_shared_terminal(connect()?, &session)?
    } else if endpoint.is_remote() && session.continuity.live_proof().is_some() {
        return recover_device_terminal(endpoint, session, None).map_err(RestoredAttachError::from);
    } else {
        recover_terminal(endpoint, session, false)?
    };
    Ok(matches!(mode, TerminalStartMode::Attach(_)).then_some((recovered, mode)))
}

/// [`restored_attachment`] backed by the window's batched read-only recovery
/// inventory, reusing one quiet control connection and paged inventory across
/// restored qualifications on the same daemon.
pub(super) fn restored_attachment_batched(
    endpoint: crate::device::DeviceEndpoint,
    shared: bool,
    session: TerminalSession,
    inventory: &daemon_recovery::RecoveryInventory,
    window_sources: &[TerminalSession],
) -> Result<Option<(daemon_recovery::RecoveredTerminal, TerminalStartMode)>, RestoredAttachError> {
    let (recovered, mode) = if shared {
        hosted_shared_terminal_batched(endpoint, &session, inventory, window_sources)?
    } else if endpoint.is_remote() && session.continuity.live_proof().is_some() {
        return recover_device_terminal(endpoint, session, None).map_err(RestoredAttachError::from);
    } else {
        recover_terminal_batched(endpoint, session, inventory, window_sources)?
    };
    Ok(matches!(mode, TerminalStartMode::Attach(_)).then_some((recovered, mode)))
}

/// [`hosted_shared_terminal`] backed by the window's batched read-only
/// recovery inventory.
pub(super) fn hosted_shared_terminal_batched(
    endpoint: crate::device::DeviceEndpoint,
    session: &TerminalSession,
    inventory: &daemon_recovery::RecoveryInventory,
    window_sources: &[TerminalSession],
) -> Result<(daemon_recovery::RecoveredTerminal, TerminalStartMode), RestoredAttachError> {
    let socket = endpoint.socket_path().map_err(|error| error.to_string())?;
    let connect = || {
        crate::terminal::connect_ready_daemon_at(
            endpoint,
            crate::notifications::Application::Cagents,
        )
        .map_err(|error| error.to_string())
    };
    hosted_shared_terminal_from_inventory(&socket, session, inventory, window_sources, connect)
}

pub(super) fn hosted_shared_terminal_from_inventory(
    socket: &std::path::Path,
    session: &TerminalSession,
    inventory: &daemon_recovery::RecoveryInventory,
    window_sources: &[TerminalSession],
    connect: impl Fn() -> Result<crate::terminal::ReadyDaemon, String>,
) -> Result<(daemon_recovery::RecoveredTerminal, TerminalStartMode), RestoredAttachError> {
    let sources = daemon_recovery::sources_including(window_sources, session);
    let initial = inventory.snapshot_for_sources(socket, true, &sources, false, &connect)?;
    if let Some(hosted) = initial
        .terminals
        .into_iter()
        .find(|hosted| hosted.session.id == session.id)
    {
        return Ok(shared_terminal_attachment(
            hosted.session,
            initial.proof,
            initial.socket,
        ));
    }
    let refreshed = inventory.admitted_snapshot(
        socket,
        None,
        true,
        daemon_recovery::AdmissionGate::StartupState,
        &sources,
        false,
        &connect,
    )?;
    let hosted = daemon_recovery::hosted_or_missing(session, &refreshed.proof, refreshed.terminals)
        .map_err(|reason| RestoredAttachError::missing(session, reason))?;
    Ok(shared_terminal_attachment(
        hosted.session,
        refreshed.proof,
        refreshed.socket,
    ))
}

/// The exact shared terminal the ready `daemon` hosts, ready to attach.
///
/// A terminal it doesn't list is asked about again once the daemon says it
/// has finished restoring, as opening the pane does, so the answer is not one
/// a restore still in progress gave. Only an answer that waiting can't change
/// is `Unhosted`: a terminal that continues under another identity, or whose
/// work another live terminal claims, may yet be followed by the registry,
/// and a daemon still restoring or out of reach may yet list it, so those stay
/// refusals the startup gate retries.
#[cfg(test)]
pub(super) fn hosted_shared_terminal(
    daemon: crate::terminal::ReadyDaemon,
    session: &TerminalSession,
) -> Result<(daemon_recovery::RecoveredTerminal, TerminalStartMode), RestoredAttachError> {
    let crate::terminal::ReadyDaemon { socket, mut client } = daemon;
    let terminals = daemon_recovery::inventory_proving_absence(
        session,
        &mut client,
        daemon_recovery::list_terminals,
        daemon_recovery::ensure_admitted,
    )?;
    let proof = client.proof().clone();
    let hosted = daemon_recovery::hosted_or_missing(session, &proof, terminals)
        .map_err(|reason| RestoredAttachError::missing(session, reason))?;
    Ok(shared_terminal_attachment(hosted.session, proof, socket))
}

pub(super) fn recovered_start_mode(
    recovered: &daemon_recovery::RecoveredTerminal,
) -> Result<TerminalStartMode, String> {
    if recovered.already_closed {
        Ok(TerminalStartMode::AlreadyClosed)
    } else if recovered.attach_completed {
        Ok(TerminalStartMode::Attach(
            recovered
                .expected_host
                .clone()
                .ok_or("completed holder has no owning background service")?,
        ))
    } else {
        terminal_start_mode(&recovered.session)
    }
}

fn recover_terminal_batched(
    endpoint: crate::device::DeviceEndpoint,
    session: TerminalSession,
    inventory: &daemon_recovery::RecoveryInventory,
    window_sources: &[TerminalSession],
) -> Result<(daemon_recovery::RecoveredTerminal, TerminalStartMode), String> {
    let recovered =
        daemon_recovery::reconcile_batched(endpoint, session, inventory, window_sources)?;
    let mode = recovered_start_mode(&recovered)?;
    Ok((recovered, mode))
}

/// Finds the terminal a start should attach to, or the launch it should make.
pub(super) fn recover_terminal(
    endpoint: crate::device::DeviceEndpoint,
    session: TerminalSession,
    explicit_retry: bool,
) -> Result<(daemon_recovery::RecoveredTerminal, TerminalStartMode), String> {
    let recovered = daemon_recovery::reconcile(endpoint, session, explicit_retry)?;
    let mode = recovered_start_mode(&recovered)?;
    Ok((recovered, mode))
}

/// Why a device whose cagents predates [`RecoverTerminal`] can't look for a
/// terminal its daemon doesn't list.
///
/// [`RecoverTerminal`]: crate::terminal_ipc::named::RecoverTerminal
pub(super) const RECOVERY_NEEDS_UPDATE: &str =
    "Update cagents on the selected device to recover this saved terminal";

pub(super) fn recover_device_terminal(
    endpoint: crate::device::DeviceEndpoint,
    source: TerminalSession,
    open: Option<crate::terminal_ipc::named::TerminalRecoveryOpen>,
) -> Result<Option<(daemon_recovery::RecoveredTerminal, TerminalStartMode)>, String> {
    let daemon = if open.is_some() {
        crate::terminal::connect_ready_daemon_for_explicit_action_at(endpoint)
            .map_err(|error| error.to_string())?
    } else {
        let socket = endpoint
            .existing_socket_path()
            .map_err(|error| error.to_string())?;
        let client =
            crate::control::ControlClient::connect(&socket).map_err(|error| error.to_string())?;
        crate::terminal::ReadyDaemon { socket, client }
    };
    recover_device_terminal_on(daemon, source, open)
}

pub(super) fn recover_device_terminal_on(
    crate::terminal::ReadyDaemon { socket, mut client }: crate::terminal::ReadyDaemon,
    source: TerminalSession,
    open: Option<crate::terminal_ipc::named::TerminalRecoveryOpen>,
) -> Result<Option<(daemon_recovery::RecoveredTerminal, TerminalStartMode)>, String> {
    use crate::terminal_ipc::capabilities::Capability;

    if !client.supports(Capability::RecoverTerminal) {
        let proof = client.proof().clone();
        if !source.continuity.can_resume_live(&proof) {
            return Err(RECOVERY_NEEDS_UPDATE.into());
        }
        let terminals = client.list().map_err(|error| error.reason())?;
        let existing =
            crate::terminal::recovery::live_on_original_host(&source, &proof, &terminals)
                .ok_or(RECOVERY_NEEDS_UPDATE)?;
        return Ok(Some(shared_terminal_attachment(
            existing.session.clone(),
            proof,
            socket,
        )));
    }
    let recovered = client
        .recover_terminal_on_device(crate::terminal_ipc::named::RecoverTerminal {
            source,
            open: open.map(Box::new),
        })
        .map_err(|error| error.reason())?;
    Ok(recovered.map(|recovered| {
        let proof = client.proof().clone();
        (
            daemon_recovery::RecoveredTerminal {
                attach_completed: recovered.completed,
                already_closed: false,
                session: recovered.session,
                expected_host: Some(proof.clone()),
                recovery_lease: None,
                socket: Some(socket),
            },
            TerminalStartMode::AttachRecovered {
                proof,
                worker: recovered.worker,
                started_here: recovered.started_here,
            },
        )
    }))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn open_terminal(
    endpoint: crate::device::DeviceEndpoint,
    admission: Option<&workspace_model_sync::WorkspaceWriteAdmission>,
    card: CardId,
    recovered: daemon_recovery::RecoveredTerminal,
    mode: TerminalStartMode,
    config: TerminalConfig,
    sender: async_channel::Sender<TerminalWakeup>,
    created: bool,
    retry_source: Option<crate::workspace_model::views::CapturedTerminalSource>,
) -> Result<StartedTerminal, String> {
    let recovery_lease = recovered.recovery_lease;
    let mut session = recovered.session;
    let mut expected_host = recovered.expected_host;
    // A daemon the recovery already proved ready isn't proven again; the
    // worker's own connection is the attachment's. One that died since is
    // therefore not started again here: its attach fails, and only a
    // launch with no proof to keep would have gone ahead on a new daemon,
    // which the pane's Retry still does.
    let socket = recovered.socket;
    let spawned = matches!(
        &mode,
        TerminalStartMode::Spawn(_)
            | TerminalStartMode::AttachRecovered {
                started_here: true,
                ..
            }
    );
    if spawned && admission.is_none() {
        return Err(chat_ui::WAITING_FOR_WORKSPACE.into());
    }
    let wake = move |wake: crate::terminal::TerminalWake| {
        // Each terminal source coalesces visual and semantic edges until the
        // app acknowledges them. The unbounded app queue is therefore O(live
        // cards), not O(terminal event volume), and cannot strand a source
        // edge because a fixed queue filled.
        let _ = sender.try_send(TerminalWakeup {
            card,
            generation: wake.generation,
        });
    };
    if mode == TerminalStartMode::AlreadyClosed {
        return Err("This terminal already closed and cannot be started automatically.".into());
    }
    let socket = match socket {
        Some(socket) => socket,
        None => crate::terminal::ensure_daemon_ready_on(
            endpoint,
            crate::notifications::Application::Cagents,
        )
        .map_err(|error| error.to_string())?,
    };
    tracing::debug!(target: "cagents::pane_open", stage = "daemon_ready", ?card, terminal = %session.id);
    let handle = match mode {
        TerminalStartMode::Attach(proof) => {
            HostedTerminalHandle::connect_at(socket, session.id, Some(proof), wake)
        }
        TerminalStartMode::AttachRecovered { proof, worker, .. } => {
            HostedTerminalHandle::connect_recovered_at(socket, session.id, proof, worker, wake)
        }
        TerminalStartMode::AlreadyClosed => {
            return Err("This terminal already closed and cannot be started automatically.".into());
        }
        TerminalStartMode::Spawn(recipe) => {
            if endpoint.is_remote()
                && session.transcript_path.is_none()
                && crate::terminal::records_output(&recipe)
            {
                let mut client = crate::control::ControlClient::connect(&socket)
                    .map_err(|error| error.reason())?;
                if expected_host
                    .as_ref()
                    .is_some_and(|proof| proof != client.proof())
                {
                    return Err(
                        "The background service changed. Try starting the terminal again.".into(),
                    );
                }
                session.transcript_path = client
                    .prepare_terminal_transcript(session.id, None)
                    .map_err(|error| error.reason())?;
                expected_host = Some(client.proof().clone());
            }
            let mut launch = session.clone();
            launch.launch = recipe;
            if let Some(capture) = retry_source {
                HostedTerminalHandle::retry_shared_at(
                    socket,
                    launch,
                    config,
                    expected_host,
                    capture,
                    wake,
                )
            } else {
                HostedTerminalHandle::attach_or_spawn_at(
                    socket,
                    launch,
                    config,
                    expected_host,
                    wake,
                )
            }
        }
    }
    .map_err(|error| error.to_string())?;
    // The daemon may wait up to its holder startup timeout before it can send
    // Spawned. Keep the handle alive through that reply and a reconnect grace.
    handle.wait_until_attached(crate::terminal::SPAWN_START_TIMEOUT + Duration::from_secs(10))?;
    drop(recovery_lease);
    let mut surface = TerminalSurface::from(handle);
    if spawned || created {
        surface = surface.spawned();
    }
    Ok(StartedTerminal {
        handle: surface,
        session,
        spawned,
        save_failure: None,
    })
}

pub(super) fn terminal_start_mode(session: &TerminalSession) -> Result<TerminalStartMode, String> {
    match &session.continuity {
        TerminalContinuity::Live { .. } | TerminalContinuity::DetachedSameBoot { .. } => {
            let proof = session
                .continuity
                .live_proof()
                .expect("proof-backed continuity has a host proof");
            if proof.is_complete() {
                Ok(TerminalStartMode::Attach(proof))
            } else {
                Err("This terminal could not be reattached. Start it again to continue.".into())
            }
        }
        TerminalContinuity::RelaunchAvailable { recipe, .. } => {
            terminal_relaunch_recipe(session, recipe).map(TerminalStartMode::Spawn)
        }
        TerminalContinuity::Exited { .. } => {
            Err("This terminal has exited. Start it again to continue.".into())
        }
        TerminalContinuity::Failed { typed_error, .. } => Err(format!(
            "This terminal cannot resume: {}. Start it again to continue.",
            typed_error.message
        )),
    }
}
