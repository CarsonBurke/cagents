use std::{
    path::{Path, PathBuf},
    time::Duration,
};

#[cfg(test)]
use crate::upgrade::ensure_no_surviving_process;
use crate::{
    control::ControlClient,
    model::{HostSessionProof, TerminalSession, agent_recovery::reopens_unconfirmed_conversation},
    terminal::{ReadyDaemon, connect_ready_daemon, ipc::TerminalDescriptor},
    upgrade::{ScanError, UnreadableProcess, exact_conversation},
};

pub(super) struct RecoveredTerminal {
    /// An authenticated held terminal may have completed while orphaned. Attach
    /// its final grid and exit status instead of launching its recipe again.
    pub(super) attach_completed: bool,
    pub(super) session: TerminalSession,
    pub(super) expected_host: Option<HostSessionProof>,
    pub(super) recovery_lease: Option<crate::daemon::RecoveryLease>,
    /// The daemon socket this recovery already proved ready, which the
    /// attachment connects to without proving it again. `None` when the
    /// recovery didn't need the daemon.
    pub(super) socket: Option<PathBuf>,
}

/// Match the work represented by two terminal records within one proven
/// recovery lineage. An agent needs an exact conversation; a plain terminal
/// needs the same launch recipe. Recognition-only evidence can invalidate the
/// launch's conversation, and conflicting exact IDs prevent attachment.
pub(super) fn same_recovery_content(saved: &TerminalSession, hosted: &TerminalSession) -> bool {
    let identity = |session: &TerminalSession| {
        if session
            .resume_hint
            .as_deref()
            .is_some_and(|hint| reopens_unconfirmed_conversation(hint, &session.launch))
        {
            return Ok(None);
        }
        let direct = exact_conversation(&session.launch);
        let resume = session
            .agent_resume_recipe()
            .as_ref()
            .and_then(exact_conversation);
        if direct.is_some() && resume.is_some() && direct != resume {
            return Err(());
        }
        Ok(direct.or(resume))
    };
    match (identity(saved), identity(hosted)) {
        (Ok(Some(saved)), Ok(Some(hosted))) => saved == hosted,
        (Ok(None), Ok(None)) => {
            saved.resume_hint.is_none()
                && hosted.resume_hint.is_none()
                && crate::agent::Provider::from_program(&saved.launch.program).is_none()
                && crate::agent::Provider::from_program(&hosted.launch.program).is_none()
                && saved.launch == hosted.launch
        }
        _ => false,
    }
}

/// Discovery is separate from attachment: an existing handle never changes its
/// proof or replays buffered input into the replacement terminal.
pub(super) fn reconcile(
    session: TerminalSession,
    explicit_retry: bool,
) -> Result<RecoveredTerminal, String> {
    if session.continuity.live_proof().is_none() {
        return reconcile_without_proof(session, explicit_retry, || {
            connect_ready_daemon().map_err(|error| error.to_string())
        });
    }
    let ReadyDaemon { socket, client } =
        connect_ready_daemon().map_err(|error| error.to_string())?;
    let id = session.id;
    reconcile_on(
        session,
        explicit_retry,
        &socket,
        || Leased::Fresh(Box::new(client)).or_reconnect(&socket),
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
        session,
        expected_host: None,
        recovery_lease: None,
        socket,
    })
}

/// Resolve saved-pane ownership at its captured endpoint without starting a daemon.
/// The caller may attach the result, but must not execute a returned replay plan.
/// `client` is already connected to `socket`, and is asked again rather than
/// connecting a second time, unless its daemon was replaced meanwhile.
pub(super) fn inspect_saved_at(
    session: TerminalSession,
    socket: &Path,
    client: &mut ControlClient,
) -> Result<RecoveredTerminal, String> {
    reconcile_on(
        session,
        false,
        socket,
        || Leased::Held(client).or_reconnect(socket),
        Path::new("/proc"),
        holder_of_kind,
    )
}

/// The connection a recovery reads once it holds the recovery lease.
enum Leased<'a> {
    /// A connection the caller keeps using after the recovery.
    Held(&'a mut ControlClient),
    Fresh(Box<ControlClient>),
}

impl Leased<'_> {
    /// Keeps a connection made before the lease, which can wait out another
    /// recovery for seconds, only while it is quiet: a daemon that shut down
    /// or crashed meanwhile has said so or closed it. A replacement daemon is
    /// read through a new connection, under its own proof, as a recovery
    /// that connected after the lease would read it.
    fn or_reconnect(self, socket: &Path) -> Result<Self, String> {
        if self.client().is_quiet() {
            return Ok(self);
        }
        ControlClient::connect(socket)
            .map(|client| Self::Fresh(Box::new(client)))
            .map_err(|error| error.to_string())
    }

    fn client(&self) -> &ControlClient {
        match self {
            Self::Held(client) => client,
            Self::Fresh(client) => client,
        }
    }

    fn client_mut(&mut self) -> &mut ControlClient {
        match self {
            Self::Held(client) => client,
            Self::Fresh(client) => client,
        }
    }
}

const CONVERSATION_HELD: &str = "the saved agent conversation is already hosted by another terminal; preserving the live session";

fn refuse_conversation_held_elsewhere(
    session: &TerminalSession,
    client: &mut ControlClient,
) -> Result<(), String> {
    let proof = client.proof().clone();
    let terminals = client.list().map_err(|error| error.to_string())?;
    if conversation_hosted_elsewhere(session, &proof, &terminals) {
        return Err(CONVERSATION_HELD.into());
    }
    Ok(())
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

/// Whether the daemon admits ordinary requests, so that an inventory it gives
/// now can show a terminal is gone. It answers this even while it restores,
/// so a pane can say why it is waiting rather than relay the refusal.
pub(super) fn admitted(state: crate::terminal::ipc::StartupState) -> Result<(), String> {
    use crate::terminal::ipc::StartupState;
    match state {
        StartupState::Ready => Ok(()),
        StartupState::Restoring { .. } => Err(super::terminal_failure::TERMINALS_RESTORING.into()),
        StartupState::Retained { detail } => Err(format!(
            "Startup recovery retained original ownership: {detail}"
        )),
    }
}

/// [`admitted`], asked of a connected daemon.
pub(super) fn ensure_admitted(client: &mut ControlClient) -> Result<(), String> {
    admitted(client.startup_state().map_err(|error| error.to_string())?)
}

pub(super) fn list_terminals(
    client: &mut ControlClient,
) -> Result<Vec<TerminalDescriptor>, String> {
    client.list().map_err(|error| error.to_string())
}

pub(super) fn list_terminals_for_source(
    client: &mut ControlClient,
    source: &TerminalSession,
) -> Result<Vec<TerminalDescriptor>, String> {
    client
        .list_for_terminal_sources([source])
        .map_err(|error| error.to_string())
}

/// What a shared pane attaches to: its terminal if the daemon hosts it, and
/// otherwise what Retry will find, once an absence can be shown.
pub(super) fn hosted_proving_absence(
    session: &TerminalSession,
    client: &mut ControlClient,
) -> Result<TerminalDescriptor, String> {
    let terminals = inventory_proving_absence(session, client, list_terminals, ensure_admitted)?;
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

/// The live terminal that carries on a saved terminal's work, if a proven
/// lineage names one. An error means a live terminal has a conflicting claim
/// that recovery must preserve.
pub(super) fn adoptable_lineage<'a>(
    session: &TerminalSession,
    expected: &HostSessionProof,
    proof: &HostSessionProof,
    terminals: &'a [TerminalDescriptor],
) -> Result<Option<&'a TerminalDescriptor>, &'static str> {
    // A committed checkpoint or authenticated holder receipt authorizes this
    // exact lineage. Ordinary ID coincidence remains forbidden.
    if proof != expected {
        if let Some(restored) = terminals.iter().find(|terminal| {
            terminal.upgrade_sources.iter().any(|source| {
                source.id == session.id
                    && source.launch == session.launch
                    && source.continuity.live_proof().as_ref() == Some(expected)
            }) && (terminal.session.continuity.can_resume_live(proof)
                || matches!(
                    &terminal.session.continuity,
                    crate::model::TerminalContinuity::RelaunchAvailable { .. }
                ))
        }) {
            return Ok(Some(restored));
        }
        if terminals
            .iter()
            .any(|terminal| terminal.session.id == session.id)
        {
            return Err(
                "a different daemon owns this terminal ID; preserving that session instead of retargeting it",
            );
        }
    }
    // Recovery can span more than one daemon replacement. Upgrade receipts
    // describe only the latest handoff, while the stable recovery origin still
    // identifies the saved card's process lineage. Adopt a live descendant
    // only when its exact conversation or plain terminal recipe agrees too.
    let origin = session.recovery_origin.unwrap_or(session.id);
    let mut related = terminals.iter().filter(|terminal| {
        terminal.session.recovery_origin == Some(origin)
            && terminal.session.continuity.can_resume_live(proof)
    });
    let mut descendants = related
        .clone()
        .filter(|terminal| same_recovery_content(session, &terminal.session));
    if let Some(restored) = descendants.next() {
        if descendants.next().is_some() {
            return Err("multiple live terminals claim this saved conversation");
        }
        return Ok(Some(restored));
    }
    if related.next().is_some() {
        return Err(
            "a live terminal shares this recovery lineage but its command or conversation differs; preserving it",
        );
    }
    Ok(None)
}

/// Whether another live terminal already resumed this saved conversation.
pub(super) fn conversation_hosted_elsewhere(
    session: &TerminalSession,
    proof: &HostSessionProof,
    terminals: &[TerminalDescriptor],
) -> bool {
    session
        .agent_resume_recipe()
        .as_ref()
        .and_then(exact_conversation)
        .is_some_and(|identity| {
            terminals.iter().any(|terminal| {
                terminal.session.continuity.can_resume_live(proof)
                    && terminal
                        .session
                        .agent_resume_recipe()
                        .as_ref()
                        .and_then(exact_conversation)
                        == Some(identity)
            })
        })
}

/// A terminal Retry reaches without replacing anything.
enum Reached<'a> {
    /// The saved terminal, still live under the daemon that started it.
    Live(&'a TerminalDescriptor),
    /// What its committed lineage restored under another daemon.
    Lineage(&'a TerminalDescriptor),
}

/// What Retry reaches in this inventory. A lineage conflict is an answer too:
/// a terminal the daemon lists already holds this work.
fn reached<'a>(
    session: &TerminalSession,
    expected: &HostSessionProof,
    proof: &HostSessionProof,
    terminals: &'a [TerminalDescriptor],
) -> Result<Option<Reached<'a>>, String> {
    if proof == expected
        && let Some(terminal) = terminals.iter().find(|terminal| {
            terminal.session.id == session.id && terminal.session.launch == session.launch
        })
        && terminal.session.continuity.can_resume_live(expected)
    {
        return Ok(Some(Reached::Live(terminal)));
    }
    Ok(adoptable_lineage(session, expected, proof, terminals)?.map(Reached::Lineage))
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
                .map(|client| Leased::Fresh(Box::new(client)))
                .map_err(|error| error.to_string())
        },
        proc_root,
        holder,
    )
}

/// Recovers `session` against the daemon at `socket`, read through the
/// connection `connect` gives once the recovery lease is held.
fn reconcile_on<'a>(
    session: TerminalSession,
    explicit_retry: bool,
    socket: &Path,
    connect: impl FnOnce() -> Result<Leased<'a>, String>,
    proc_root: &Path,
    holder: impl Fn(
        crate::model::TerminalId,
        crate::daemon::holder_registry::Kind,
    ) -> Result<Option<i32>, String>,
) -> Result<RecoveredTerminal, String> {
    let expected = session
        .continuity
        .live_proof()
        .ok_or("terminal has no live proof")?;
    if !expected.is_complete() {
        return Err("terminal ownership proof is incomplete; automatic recovery is unsafe".into());
    }
    // Hold one runtime-wide lease from fresh discovery through successful attachment.
    // A second card or UI must observe the first recovery's newly hosted conversation.
    let recovery_lease = Some(
        crate::daemon::RecoveryLease::acquire(socket, Duration::from_secs(5))
            .map_err(|error| format!("cannot serialize terminal recovery: {error}"))?,
    );
    let mut client = connect()?;
    let client = client.client_mut();
    let proof = client.proof().clone();
    let mut terminals = list_terminals_for_source(client, &session)?;
    // A daemon still restoring lists and attaches, so a terminal it lists is
    // reached as before. One it doesn't list may be among those still being
    // restored, and the replacement a press would go on to ask for is refused
    // until then, so the press says that, and reads the inventory again once
    // the daemon is ready.
    if explicit_retry && reached(&session, &expected, &proof, &terminals)?.is_none() {
        ensure_admitted(client)?;
        terminals = list_terminals_for_source(client, &session)?;
    }
    match reached(&session, &expected, &proof, &terminals)? {
        Some(Reached::Live(terminal)) => {
            return Ok(RecoveredTerminal {
                attach_completed: false,
                session: terminal.session.clone(),
                expected_host: Some(expected),
                recovery_lease,
                socket: Some(socket.to_owned()),
            });
        }
        Some(Reached::Lineage(restored)) => {
            crate::daemon::replacement_owner(socket, &proof)
                .map_err(|error| format!("cannot establish upgraded daemon ownership: {error}"))?;
            return Ok(RecoveredTerminal {
                attach_completed: !restored.session.continuity.can_resume_live(&proof),
                session: restored.session.clone(),
                expected_host: Some(proof),
                recovery_lease,
                socket: Some(socket.to_owned()),
            });
        }
        None => {}
    }
    let original = terminals.iter().find(|terminal| {
        terminal.session.id == session.id && terminal.session.launch == session.launch
    });
    // An earlier recovery may already have replaced this terminal in the
    // same daemon. Discover that authenticated live descendant before offering
    // replay of the completed original; replay would duplicate its process.
    if proof == expected {
        let terminal = original.ok_or(
            "the original daemon is live but no matching terminal exists; relaunch is unsafe",
        )?;
        if !matches!(
            terminal.session.continuity,
            crate::model::TerminalContinuity::RelaunchAvailable { .. }
        ) {
            return Err(
                "the original terminal's exit is not established; preserving its identity".into(),
            );
        }
        if !explicit_retry {
            return Err(
                "the terminal exited while disconnected; use Retry to launch it again".into(),
            );
        }
    }
    let owner = crate::daemon::replacement_owner(socket, &proof)
        .map_err(|error| format!("cannot establish replacement daemon ownership: {error}"))?;
    // Explicit replay changes only the recipe policy, never the ownership evidence.
    let plan = crate::upgrade::recovery_plan(&session);
    let planned_recipe = plan
        .as_ref()
        .map_or_else(|_| session.launch.clone(), |(recipe, _)| recipe.clone());
    // A lost Spawn reply is not evidence that Spawn failed. Use one stable
    // candidate per source/daemon and discover it before authorizing a replay.
    let mut replacement_id = recovery_terminal_id(session.id, &proof);
    while let Some(candidate) = terminals
        .iter()
        .find(|terminal| terminal.session.id == replacement_id)
    {
        if candidate.session.launch != planned_recipe {
            return Err(
                "the pending recovery identity belongs to a different command; preserving it"
                    .into(),
            );
        }
        if candidate.session.continuity.can_resume_live(&proof) {
            return Ok(RecoveredTerminal {
                attach_completed: false,
                session: candidate.session.clone(),
                expected_host: Some(proof),
                recovery_lease,
                socket: Some(socket.to_owned()),
            });
        }
        if !explicit_retry
            || !matches!(
                candidate.session.continuity,
                crate::model::TerminalContinuity::RelaunchAvailable { .. }
            )
        {
            return Err("the recovered command already ran or its state is uncertain; use Retry only after checking its result".into());
        }
        replacement_id = recovery_terminal_id(replacement_id, &proof);
    }
    if conversation_hosted_elsewhere(&session, &proof, &terminals) {
        return Err(CONVERSATION_HELD.into());
    }
    // A holder doesn't carry the terminal's markers, so the scan below can't see
    // one. Only a terminal the daemon saw exit keeps a holder with nothing running
    // in it, there to keep the output. A terminal handed over lists without an
    // exit and may still be running. A native provider can outlive its terminal.
    use crate::daemon::holder_registry::Kind;
    for terminal in [session.id, replacement_id] {
        let exited = terminals.iter().any(|listed| {
            listed.session.id == terminal
                && matches!(
                    listed.session.continuity,
                    crate::model::TerminalContinuity::RelaunchAvailable {
                        last_exit: Some(_),
                        ..
                    }
                )
        });
        for kind in [Kind::Terminal, Kind::Native] {
            if exited && kind == Kind::Terminal {
                continue;
            }
            if let Some(pid) = holder(terminal, kind).map_err(|error| {
                tracing::warn!(%error, %terminal, "could not read the holder record for Retry");
                unfinished_check_refusal()
            })? {
                return Err(format!(
                    "This terminal may still be running in process {pid}, which the daemon isn't showing, {NOTHING_STARTED}: a second copy would run beside it. If you no longer need what it was running, stop that process, then use Retry or Close again. Otherwise leave the pane in place."
                ));
            }
        }
    }
    if let Some(survivor) = crate::upgrade::surviving_process(&session, owner, proc_root, &[])
        .map_err(|error| {
            tracing::warn!(%error, terminal = %session.id, "could not finish the process check for Retry");
            match error {
                ScanError::Unreadable(processes) => unreadable_retry_refusal(&processes),
                ScanError::Incomplete(_) => unfinished_check_refusal(),
            }
        })?
    {
        return Err(survivor_refusal(
            &survivor,
            NOTHING_STARTED,
            "use Retry or Close again",
        ));
    }
    // Recheck the lease after process inspection. If discovery raced replacement,
    // do not authorize a launch against either incarnation.
    if crate::daemon::replacement_owner(socket, &proof)
        .map_err(|error| format!("daemon ownership changed during recovery: {error}"))?
        != owner
    {
        return Err("daemon ownership changed during recovery".into());
    }
    let (recipe, kind) = match plan {
        Ok((recipe, kind)) => (recipe, kind.label()),
        Err(_) if explicit_retry => (session.launch.clone(), "explicit replay"),
        Err(error) => return Err(error),
    };
    tracing::info!(
        terminal = %session.id,
        replacement = %replacement_id,
        program = %recipe.program,
        cwd = %recipe.working_directory.display(),
        recovery = kind,
        "relaunching a terminal whose daemon is gone"
    );
    let mut replacement = super::fresh_terminal_relaunch(&session)?;
    replacement.id = replacement_id;
    // Named for the identity it now records. A file named for any other is
    // neither openable as this terminal's nor kept by the next launch's prune.
    replacement.transcript_path = super::transcript_path_for(&recipe, replacement_id);
    replacement.recovery_origin = Some(session.recovery_origin.unwrap_or(session.id));
    replacement.launch = recipe.clone();
    replacement.continuity = crate::model::TerminalContinuity::RelaunchAvailable {
        recipe,
        last_exit: None,
    };
    Ok(RecoveredTerminal {
        attach_completed: false,
        session: replacement,
        expected_host: Some(proof),
        recovery_lease,
        socket: Some(socket.to_owned()),
    })
}

/// Why Close kept a pane, for the person who asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptPane {
    pub(crate) reason: String,
    /// When these are all that's in the way, the person may close the pane and
    /// leave them running. Empty otherwise.
    pub(crate) unreadable: Vec<UnreadableProcess>,
}

impl From<String> for KeptPane {
    fn from(reason: String) -> Self {
        Self {
            reason,
            unreadable: Vec::new(),
        }
    }
}

impl From<&str> for KeptPane {
    fn from(reason: &str) -> Self {
        reason.to_owned().into()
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
pub(super) fn prove_not_hosted_for(
    session: &TerminalSession,
    leave: &[UnreadableProcess],
    authority: &super::shared_views::TerminalCleanupAuthority,
) -> Result<super::shared_views::TerminalRemovalReceipt, KeptPane> {
    // A remote or agent-scoped window sees neither this daemon's lease nor the
    // processes behind it, so nothing it can read here would prove an absence.
    if crate::device::is_remote()
        || crate::agent_execution::Authority::from_environment()
            .token()
            .is_some()
    {
        return Err(
            "This window can't check whether the terminal is still running, so the pane was kept. Close it from a local Cagents window."
                .into(),
        );
    }
    let socket = crate::terminal::ipc::daemon_socket_path().map_err(|_| UNREACHABLE)?;
    prove_not_hosted_with(
        session,
        &socket,
        Path::new("/proc"),
        registered_holder,
        leave,
        |client| {
            let basis = authority
                .read_basis(client, session)
                .map_err(|_| KeptPane::from(STILL_HOSTED))?;
            match basis {
                crate::workspace_model::views::TerminalRemovalBasis::Absent { .. }
                    if authority.permits_resolved(&basis) =>
                {
                    Ok(basis)
                }
                _ => Err(STILL_HOSTED.into()),
            }
        },
    )
    .map(|basis| authority.receipt(basis))
}

const UNREACHABLE: &str = "Cagents can't reach its daemon, so this terminal may still be running. The pane was kept. Close it again once the daemon is back.";
const STILL_HOSTED: &str = "The daemon still has this terminal, so the pane was kept. Use Retry or Reconnect on the pane to use it.";
const CONTINUED: &str = "A running terminal continues this one, so the pane was kept. Use Retry or Reconnect on the pane if it offers them, or stop that terminal and close the pane again.";
/// Retry holds the lease through attachment, so waiting longer than this would
/// leave the pane looking unresponsive to a click on Close.
const LEASE_WAIT: Duration = if cfg!(test) {
    Duration::from_millis(50)
} else {
    Duration::from_secs(5)
};

fn holder_of_kind(
    terminal: crate::model::TerminalId,
    kind: crate::daemon::holder_registry::Kind,
) -> Result<Option<i32>, String> {
    crate::daemon::holder_registry::holding_process(terminal, kind)
        .map_err(|error| error.to_string())
}

/// A holder that this daemon didn't adopt is alive, and unlisted, by design.
fn registered_holder(terminal: crate::model::TerminalId) -> Result<Option<i32>, String> {
    use crate::daemon::holder_registry::Kind;
    for kind in [Kind::Terminal, Kind::Native] {
        if let Some(pid) = holder_of_kind(terminal, kind)? {
            return Ok(Some(pid));
        }
    }
    Ok(None)
}

/// Retry refuses too, so it isn't a way out of this one.
fn unadopted_refusal(pid: i32) -> String {
    format!(
        "This terminal may still be running in process {pid}, which the daemon isn't showing, so the pane was kept. Retry can't reach that process. If you no longer need what it was running, stop it, then close the pane again. Otherwise leave the pane in place."
    )
}

#[cfg(test)]
fn prove_not_hosted_at(
    session: &TerminalSession,
    socket: &Path,
    proc_root: &Path,
    holder: impl FnOnce(crate::model::TerminalId) -> Result<Option<i32>, String>,
    leave: &[UnreadableProcess],
) -> Result<(), KeptPane> {
    prove_not_hosted_with(session, socket, proc_root, holder, leave, |_| Ok(()))
}

fn prove_not_hosted_with<T>(
    session: &TerminalSession,
    socket: &Path,
    proc_root: &Path,
    holder: impl FnOnce(crate::model::TerminalId) -> Result<Option<i32>, String>,
    leave: &[UnreadableProcess],
    capture: impl FnOnce(&mut ControlClient) -> Result<T, KeptPane>,
) -> Result<T, KeptPane> {
    let completed = matches!(
        session.continuity,
        crate::model::TerminalContinuity::Exited { .. }
            | crate::model::TerminalContinuity::RelaunchAvailable {
                last_exit: Some(_),
                ..
            }
    );
    if !completed
        && session
            .continuity
            .live_proof()
            .filter(HostSessionProof::is_complete)
            .is_none()
    {
        return Err("This pane's saved identity is incomplete, so Cagents can't confirm its terminal has stopped. The pane was kept, and there's no way to close it yet.".into());
    }
    // Retry holds this from discovery through attachment, so an absence read
    // here cannot be a replacement another window is starting.
    let _lease = crate::daemon::RecoveryLease::acquire(socket, LEASE_WAIT).map_err(|error| {
        match error {
            crate::daemon::PlatformError::Io(error)
                if error.kind() == std::io::ErrorKind::TimedOut =>
            {
                "Another terminal is being recovered, so the pane was kept. Close it again in a moment."
            }
            _ => UNREACHABLE,
        }
    })?;
    let mut client = ControlClient::connect(socket).map_err(|_| UNREACHABLE)?;
    let current = client.proof().clone();
    if !current.is_complete() {
        return Err(UNREACHABLE.into());
    }
    // A daemon stuck in startup recovery still answers inventory reads, and that
    // inventory can be partial. This request is refused until it admits work.
    client.daemon_version().map_err(|_| UNREACHABLE)?;
    let basis = capture(&mut client)?;
    let terminals = list_terminals_for_source(&mut client, session).map_err(|_| UNREACHABLE)?;
    let chats = client.list_chats().map_err(|_| UNREACHABLE)?;
    let (_, agents) = client.read_workspace_agents().map_err(|_| UNREACHABLE)?;
    if terminals
        .iter()
        .any(|hosted| hosted.session.id == session.id)
    {
        return Err(STILL_HOSTED.into());
    }
    let origin = session.recovery_origin.unwrap_or(session.id);
    if terminals.iter().any(|hosted| {
        hosted
            .upgrade_sources
            .iter()
            .any(|source| source.id == session.id)
            || (hosted.session.recovery_origin == Some(origin)
                && hosted.session.continuity.can_resume_live(&current))
    }) {
        return Err(CONTINUED.into());
    }
    if chats.iter().any(|chat| {
        chat.id == session.id
            || chat
                .terminal
                .as_ref()
                .is_some_and(|terminal| terminal.id == session.id)
    }) {
        return Err("A conversation still uses this terminal, so the pane was kept. Close that conversation, then close this pane.".into());
    }
    // Removing the pane would leave an open agent with no way to show it,
    // unless the pane is that agent's own conversation, whose provider is gone
    // from the daemon: closing it is then a person closing that conversation,
    // which ends its agent. It is closed last, once nothing below has kept the
    // pane, so a refusal never leaves the agent closed with its pane still open.
    let mut agent_conversation = None;
    if let Some(agent) = agents
        .iter()
        .find(|agent| !agent.closed && agent_uses_terminal(agent, session.id))
    {
        let Some(conversation) = lost_conversation_of_pane(agent, session.id, &chats) else {
            return Err(open_agent_refusal(agent, &chats, &current.boot_id).into());
        };
        agent_conversation = Some(conversation.clone());
    }
    // Authenticate the answer: reaching a socket that reports another identity
    // is not evidence that the daemon holding the runtime's lease answered.
    let owner = crate::daemon::replacement_owner(socket, &current).map_err(|_| UNREACHABLE)?;
    let cannot_confirm = || {
        "Cagents can't confirm this terminal has stopped, so the pane was kept. Try Close again in a moment. If this keeps happening, leave the pane in place.".to_owned()
    };
    if let Some(pid) = holder(session.id).map_err(|error| {
        tracing::warn!(%error, terminal = %session.id, "could not read the holder record for Close");
        cannot_confirm()
    })? {
        return Err(unadopted_refusal(pid).into());
    }
    // Check even when the saved boot is over. No process outlives its boot, but
    // a replacement started on this one carries the saved terminal's lineage
    // and stays unlisted if its daemon failed to adopt it.
    if let Some(survivor) = crate::upgrade::surviving_process(session, owner, proc_root, leave)
        .map_err(|error| {
            tracing::warn!(%error, terminal = %session.id, "could not finish the process check for Close");
            match error {
                ScanError::Unreadable(processes) => {
                    // Close anyway passes over a process only while it is the
                    // same one, which takes knowing when it started.
                    let can_leave = processes.iter().all(UnreadableProcess::identified);
                    KeptPane {
                        reason: unreadable_close_refusal(&processes, can_leave),
                        unreadable: if can_leave { processes } else { Vec::new() },
                    }
                }
                ScanError::Incomplete(_) => cannot_confirm().into(),
            }
        })?
    {
        return Err(survivor_refusal(&survivor, PANE_KEPT, "close the pane again").into());
    }
    if crate::daemon::replacement_owner(socket, &current).map_err(|_| UNREACHABLE)? != owner {
        return Err(UNREACHABLE.into());
    }
    if let Some(conversation) = agent_conversation {
        // The daemon settles it only once nothing of it can still run.
        client
            .close_retained_chat(conversation)
            .map_err(|error| KeptPane::from(lost_agent_refusal(&error.reason())))?;
        let (_, agents) = client.read_workspace_agents().map_err(|_| UNREACHABLE)?;
        if let Some(agent) = agents
            .iter()
            .find(|agent| !agent.closed && agent_uses_terminal(agent, session.id))
        {
            return Err(open_agent_refusal(agent, &chats, &current.boot_id).into());
        }
    }
    Ok(basis)
}

const NOTHING_STARTED: &str = "so nothing was started";
const PANE_KEPT: &str = "so the pane was kept";

/// "ssh-agent (PID 4242)", or "A process (PID 4242)" once it has gone.
fn named_process(name: Option<&str>, pid: u32) -> String {
    match name {
        Some(name) => format!("{name} (PID {pid})"),
        None => format!("A process (PID {pid})"),
    }
}

/// These processes don't exit with a terminal session or a moment's wait, so the
/// refusal names them and says what changes the answer, instead of "try again".
/// Each is named once; later sentences say "it" or "them".
fn unreadable_retry_refusal(processes: &[UnreadableProcess]) -> String {
    let words = Pronouns::of(processes);
    format!(
        "Cagents can't check whether {} came from this terminal, {NOTHING_STARTED}. Retry works once {} {}. To stop waiting, use Close: it can close the pane and leave {} running.",
        unreadable_list(processes),
        words.subject,
        words.exits,
        words.object,
    )
}

/// What Close says when only `processes` kept the pane. `can_leave` says the
/// dialog offers Close anyway, so the text explains what that button does.
fn unreadable_close_refusal(processes: &[UnreadableProcess], can_leave: bool) -> String {
    let words = Pronouns::of(processes);
    let checked = format!(
        "Cagents can't check whether {} came from this terminal, {PANE_KEPT}.",
        unreadable_list(processes)
    );
    if !can_leave {
        return format!(
            "{checked} Close the pane again once {} {}.",
            words.subject, words.exits
        );
    }
    let (
        Pronouns {
            subject, object, ..
        },
        keeps,
    ) = (
        words,
        if processes.len() == 1 {
            "keeps"
        } else {
            "keep"
        },
    );
    format!(
        "{checked} Close anyway removes the pane and leaves {object} running: Cagents won't stop or signal {object}. If {subject} did come from this terminal, {subject} {keeps} running with no pane to show {object}. To close the pane without leaving anything, end {object} first, then close it again."
    )
}

struct Pronouns {
    subject: &'static str,
    object: &'static str,
    exits: &'static str,
}

impl Pronouns {
    fn of(processes: &[UnreadableProcess]) -> Self {
        if processes.len() == 1 {
            Self {
                subject: "it",
                object: "it",
                exits: "exits",
            }
        } else {
            Self {
                subject: "they",
                object: "them",
                exits: "exit",
            }
        }
    }
}

/// "ssh-agent (PID 1), gpg-agent (PID 2) and sshd-session (PID 3)".
fn unreadable_list(processes: &[UnreadableProcess]) -> String {
    let names: Vec<_> = processes
        .iter()
        .map(|process| named_process(process.name.as_deref(), process.pid))
        .collect();
    match names.as_slice() {
        [] => "a process".into(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

fn unfinished_check_refusal() -> String {
    format!(
        "Cagents couldn't check every running process, {NOTHING_STARTED}: this terminal may still be running. Try Retry again in a moment. If this keeps happening, leave the pane in place."
    )
}

/// A refusal written for the reader. Any other start error is a raw backend
/// string, which a failed pane doesn't show or copy.
pub(super) fn is_retry_refusal(error: &str) -> bool {
    error.contains(NOTHING_STARTED)
}

fn survivor_refusal(
    survivor: &crate::upgrade::SurvivingProcess,
    outcome: &str,
    next: &str,
) -> String {
    use crate::upgrade::SurvivorLink;
    let process = named_process(survivor.name.as_deref(), survivor.pid);
    match &survivor.link {
        SurvivorLink::Lineage => format!(
            "{process}, started by this terminal, is still running, {outcome}. Stop it, then {next}."
        ),
        SurvivorLink::Conversation => format!(
            "{process} is still running this terminal's conversation, {outcome}. Stop it, then {next}."
        ),
        SurvivorLink::Unit(unit) => format!(
            "{process} is running in {unit}, the systemd unit this terminal was launched in, {outcome}. If it came from this terminal, stop it, then {next}. Otherwise the pane stays until that process exits."
        ),
    }
}

/// The conversation of an open agent that this pane is, when the daemon no
/// longer hosts it: what the pane's Close closes, as the conversation's own
/// Close would. A scheduled agent is its automation's to end.
fn lost_conversation_of_pane<'a>(
    agent: &'a crate::agent_execution::Agent,
    terminal: crate::model::TerminalId,
    hosted: &[crate::chat::Session],
) -> Option<&'a crate::chat::Session> {
    use crate::agent_execution::{HostedSession, Origin};
    match &agent.session {
        Some(HostedSession::Chat(chat))
            if chat.id == terminal
                && !matches!(agent.origin, Origin::Automation { .. })
                && !hosted.iter().any(|hosted| hosted.id == chat.id) =>
        {
            Some(chat)
        }
        _ => None,
    }
}

/// Why closing the agent conversation this pane is was refused, in the
/// daemon's words.
fn lost_agent_refusal(reason: &str) -> String {
    let reason = reason.trim_end_matches('.');
    format!("This pane is an open agent's conversation, which Cagents couldn't close. {reason}.")
}

/// Never names a route the daemon is certain to refuse.
fn open_agent_refusal(
    agent: &crate::agent_execution::Agent,
    hosted: &[crate::chat::Session],
    boot: &crate::model::BootId,
) -> String {
    use crate::agent_execution::Origin;
    if !agent_close_can_release(agent, hosted, boot) {
        return "An open agent still uses this terminal and Cagents can't confirm it has stopped, so the pane was kept. There's no way to close this pane yet.".into();
    }
    // The daemon only lets an agent's owner close it. A person's own shell owns
    // the agents a person started, but a shell in a Cagents terminal counts as
    // that terminal's session and is refused.
    match agent.origin {
        Origin::User => format!(
            "An open agent still uses this terminal, so the pane was kept. Close the agent first by running `cagents agent close {}` in a terminal outside Cagents, then close the pane again.",
            agent.id
        ),
        Origin::Child { .. } | Origin::Automation { .. } => "An open agent started by another session or automation still uses this terminal, so the pane was kept. Only what started it can close it. Close this pane again after that.".into(),
    }
}

/// Whether the daemon has a way to close this agent: something to stop its
/// session with, or a changed kernel boot proving that session has gone. A
/// launch still pending isn't visible from here, and neither is what the daemon
/// checks before relying on the boot, so this can be optimistic.
fn agent_close_can_release(
    agent: &crate::agent_execution::Agent,
    hosted: &[crate::chat::Session],
    boot: &crate::model::BootId,
) -> bool {
    use crate::agent_execution::{HostedSession, Origin};
    match &agent.session {
        None => true,
        Some(HostedSession::Terminal(_)) => false,
        Some(HostedSession::Chat(session)) => {
            session.closes_without_hosted_actor()
                // The daemon closes a retained actor that died without its
                // retirement once nothing of it can still run.
                || matches!(
                    session.native_continuity,
                    crate::chat::NativeContinuity::RetainedClaudeActor { .. }
                )
                || hosted.iter().any(|chat| chat.id == session.id)
                // A scheduled agent is its automation's to end, so the daemon
                // doesn't take this route for one.
                || (!matches!(agent.origin, Origin::Automation { .. })
                    && session
                        .proof
                        .as_ref()
                        .is_some_and(|saved| saved.is_complete() && saved.boot_id != *boot))
        }
    }
}

fn agent_uses_terminal(
    agent: &crate::agent_execution::Agent,
    terminal: crate::model::TerminalId,
) -> bool {
    use crate::agent_execution::HostedSession;
    agent
        .console
        .as_ref()
        .is_some_and(|console| console.id == terminal)
        || match &agent.session {
            Some(HostedSession::Terminal(session)) => session.id == terminal,
            Some(HostedSession::Chat(chat)) => {
                chat.id == terminal
                    || chat
                        .terminal
                        .as_ref()
                        .is_some_and(|source| source.id == terminal)
            }
            None => false,
        }
}

fn recovery_terminal_id(
    source: crate::model::TerminalId,
    proof: &HostSessionProof,
) -> crate::model::TerminalId {
    let mut hash = blake3::Hasher::new_derive_key("cagents terminal recovery identity v1");
    hash.update(source.as_uuid().as_bytes());
    hash.update(&serde_json::to_vec(proof).expect("host proof contains only strings"));
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&hash.finalize().as_bytes()[..16]);
    crate::model::TerminalId::from_uuid(uuid::Uuid::from_bytes(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::{HostIncarnation, HostSessionId, LaunchRecipe, TerminalContinuity, TerminalId},
        terminal::ipc::{
            ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ServerEnvelope, ServerMessage,
            ServerResponse, read_frame, write_frame,
        },
    };
    use std::{
        fs,
        fs::{File, OpenOptions},
        io,
        os::{
            fd::AsRawFd,
            unix::{fs::OpenOptionsExt, net::UnixListener},
        },
        thread,
    };

    fn proof(incarnation: &str) -> HostSessionProof {
        HostSessionProof {
            host_session_id: HostSessionId::new(incarnation),
            boot_id: crate::daemon::read_boot_id().unwrap(),
            host_incarnation: HostIncarnation::new(incarnation),
        }
    }

    fn session(path: &Path, proof: &HostSessionProof) -> TerminalSession {
        TerminalSession {
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            id: TerminalId::new(),
            launch: LaunchRecipe::shell(path.to_owned()).unwrap(),
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::DetachedSameBoot {
                host_session_id: proof.host_session_id.clone(),
                boot_id: proof.boot_id.clone(),
                host_incarnation: proof.host_incarnation.clone(),
            },
        }
    }

    fn lease(directory: &Path, proof: &HostSessionProof) -> File {
        let file = OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(directory.join("cagentsd.lock"))
            .unwrap();
        assert_eq!(
            unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        serde_json::to_writer(
            &file,
            &serde_json::json!({
                "pid": std::process::id(), "proof": proof,
            }),
        )
        .unwrap();
        file
    }

    /// A recovery that returns before the connection a test expected must fail
    /// that test, not leave it waiting on the listener.
    fn accept_within(listener: &UnixListener) -> std::os::unix::net::UnixStream {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        listener.set_nonblocking(true).unwrap();
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    return stream;
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "recovery never made the connection this test expected"
                    );
                    thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(error) => panic!("{error}"),
            }
        }
    }

    fn discovery(
        socket: &Path,
        proof: HostSessionProof,
        terminals: Vec<TerminalDescriptor>,
        probes: usize,
    ) -> thread::JoinHandle<()> {
        discovery_in(
            socket,
            proof,
            terminals,
            probes,
            crate::terminal::ipc::StartupState::Ready,
        )
    }

    /// [`discovery`] from a daemon that answers this startup state.
    fn discovery_in(
        socket: &Path,
        proof: HostSessionProof,
        terminals: Vec<TerminalDescriptor>,
        probes: usize,
        state: crate::terminal::ipc::StartupState,
    ) -> thread::JoinHandle<()> {
        let listener = UnixListener::bind(socket).unwrap();
        thread::spawn(move || {
            let mut stream = accept_within(&listener);
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let connect: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
            assert!(
                matches!(connect.request, ClientRequest::Connect { expected_host: None, ref resume } if resume.is_empty())
            );
            write_frame(
                &mut stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(connect.request_id),
                    proof: proof.clone(),
                    message: ServerMessage::Response {
                        response: ServerResponse::Connected {
                            proof: proof.clone(),
                            resumed: Vec::new(),
                        },
                    },
                },
            )
            .unwrap();
            // Recovery is read-only: it lists, and a press asks whether the
            // daemon admits it, but no Spawn, Attach, Shutdown, or Input
            // reaches this connection. A returned plan must use a fresh handle.
            while let Some(request) = read_frame::<ClientEnvelope>(&mut stream).unwrap() {
                assert_eq!(request.proof, Some(proof.clone()));
                let response = match request.request {
                    // A daemon lists in identity order.
                    ClientRequest::ListPage { after: None } => ServerResponse::ListedPage {
                        terminals: {
                            let mut terminals = terminals.clone();
                            terminals.sort_by_key(|terminal| terminal.session.id);
                            terminals
                        },
                        complete: true,
                    },
                    ClientRequest::StartupState => ServerResponse::StartupState(state.clone()),
                    other => panic!("recovery sent {other:?}"),
                };
                write_frame(
                    &mut stream,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(request.request_id),
                        proof: proof.clone(),
                        message: ServerMessage::Response { response },
                    },
                )
                .unwrap();
            }
            for _ in 0..probes {
                accept_within(&listener);
            }
        })
    }

    fn hosted(session: &TerminalSession) -> TerminalDescriptor {
        let mut descriptor =
            TerminalDescriptor::relaunchable(session.id, session.launch.clone(), None);
        descriptor.session = session.clone();
        descriptor
    }

    #[test]
    fn a_shared_pane_says_what_retry_will_find_for_a_missing_terminal() {
        use super::super::terminal_failure::{
            TERMINAL_DAEMON_RESTARTED, TERMINAL_MOVED, TERMINAL_NOT_HOSTED, TERMINAL_RETIRED,
            TERMINAL_SUPERSEDED,
        };
        let directory = tempfile::tempdir().unwrap();
        let saved_on = proof("old");
        let replacement = proof("replacement");
        let daemon = HostSessionProof {
            boot_id: crate::model::BootId::new("a-later-boot"),
            ..proof("current")
        };
        let saved = session(directory.path(), &saved_on);
        let missing = |session: &TerminalSession, proof, terminals| {
            hosted_or_missing(session, proof, terminals).err().unwrap()
        };

        // Listed under its own identity: attach, whatever else is hosted.
        let same_id = session(directory.path(), &daemon);
        assert_eq!(
            hosted_or_missing(&same_id, &daemon, vec![hosted(&same_id)])
                .unwrap()
                .session,
            same_id
        );

        // Nothing carries it on: its daemon is gone, or still runs and ended it.
        assert_eq!(missing(&saved, &daemon, Vec::new()), TERMINAL_NOT_HOSTED);
        assert_eq!(missing(&saved, &saved_on, Vec::new()), TERMINAL_RETIRED);
        let unrelated = hosted(&session(directory.path(), &daemon));
        assert_eq!(
            missing(&saved, &daemon, vec![unrelated]),
            TERMINAL_NOT_HOSTED
        );

        // A replaced daemon on this boot: its process may have survived.
        assert_eq!(
            missing(&saved, &replacement, Vec::new()),
            TERMINAL_DAEMON_RESTARTED
        );

        // A committed upgrade or a live descendant: Retry attaches to it.
        let mut upgraded = hosted(&session(directory.path(), &daemon));
        upgraded.upgrade_sources = vec![saved.clone()];
        assert_eq!(missing(&saved, &daemon, vec![upgraded]), TERMINAL_MOVED);
        let mut descendant = session(directory.path(), &daemon);
        descendant.recovery_origin = Some(saved.id);
        assert_eq!(
            missing(&saved, &daemon, vec![hosted(&descendant)]),
            TERMINAL_MOVED
        );

        // A conflicting live claim: Retry refuses to disturb it.
        let mut other_descendant = descendant.clone();
        other_descendant.id = TerminalId::new();
        assert_eq!(
            missing(
                &saved,
                &daemon,
                vec![hosted(&descendant), hosted(&other_descendant)]
            ),
            TERMINAL_SUPERSEDED
        );
        let mut same_conversation = saved.clone();
        same_conversation.launch.program = "codex".into();
        same_conversation.launch.arguments = vec![
            "resume".into(),
            "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".into(),
        ];
        let mut elsewhere = session(directory.path(), &daemon);
        elsewhere.launch = same_conversation.launch.clone();
        assert_eq!(
            missing(&same_conversation, &daemon, vec![hosted(&elsewhere)]),
            TERMINAL_SUPERSEDED
        );

        // Without a live proof Retry reconciles nothing and launches again.
        let mut ended = saved.clone();
        ended.continuity = TerminalContinuity::RelaunchAvailable {
            recipe: ended.launch.clone(),
            last_exit: None,
        };
        let mut would_match = hosted(&session(directory.path(), &daemon));
        would_match.upgrade_sources = vec![ended.clone()];
        assert_eq!(
            missing(&ended, &daemon, vec![would_match]),
            TERMINAL_NOT_HOSTED
        );
    }

    #[test]
    fn replaced_daemon_recovers_a_shell_with_fresh_identity_and_pinned_owner() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let original = session(directory.path(), &proof("old"));
        let replacement_proof = proof("replacement");
        let _lease = lease(directory.path(), &replacement_proof);
        let server = discovery(&socket, replacement_proof.clone(), Vec::new(), 2);
        let recovered = reconcile_at(original.clone(), false, &socket, directory.path()).unwrap();
        server.join().unwrap();
        assert_ne!(recovered.session.id, original.id);
        assert_eq!(recovered.session.recovery_origin, Some(original.id));
        assert_eq!(recovered.session.launch, original.launch);
        assert_eq!(recovered.expected_host, Some(replacement_proof));
        assert!(matches!(
            recovered.session.continuity,
            TerminalContinuity::RelaunchAvailable { .. }
        ));
        assert!(matches!(
            crate::daemon::RecoveryLease::acquire(&socket, Duration::ZERO),
            Err(crate::daemon::PlatformError::Io(error)) if error.kind() == io::ErrorKind::TimedOut
        ));
        drop(recovered);
        let _next_recovery =
            crate::daemon::RecoveryLease::acquire(&socket, Duration::ZERO).unwrap();
    }

    #[test]
    fn exact_live_terminal_keeps_identity_without_relaunching() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let owner = proof("live");
        let original = session(directory.path(), &owner);
        let mut descriptor =
            TerminalDescriptor::relaunchable(original.id, original.launch.clone(), None);
        descriptor.session = original.clone();
        let server = discovery(&socket, owner.clone(), vec![descriptor], 0);
        let recovered = reconcile_at(original.clone(), false, &socket, directory.path()).unwrap();
        server.join().unwrap();
        assert_eq!(recovered.session, original);
        assert_eq!(recovered.expected_host, Some(owner));
    }

    #[test]
    fn same_daemon_adopts_live_recovery_descendant_before_replay() {
        for explicit_retry in [false, true] {
            for retain_original in [false, true] {
                let directory = tempfile::tempdir().unwrap();
                let socket = directory.path().join("daemon.sock");
                let owner = proof("live");
                let original = session(directory.path(), &owner);
                let mut descendant = session(directory.path(), &owner);
                descendant.recovery_origin = Some(original.id);
                let mut descriptor = TerminalDescriptor::relaunchable(
                    descendant.id,
                    descendant.launch.clone(),
                    None,
                );
                descriptor.session = descendant.clone();
                let mut terminals = vec![descriptor];
                if retain_original {
                    terminals.push(TerminalDescriptor::relaunchable(
                        original.id,
                        original.launch.clone(),
                        None,
                    ));
                }
                let _lease = lease(directory.path(), &owner);
                let server = discovery(&socket, owner.clone(), terminals, 1);
                let recovered =
                    reconcile_at(original, explicit_retry, &socket, directory.path()).unwrap();
                server.join().unwrap();
                assert_eq!(recovered.session, descendant);
                assert_eq!(recovered.expected_host, Some(owner));
                assert!(!recovered.attach_completed);
            }
        }
    }

    #[test]
    fn same_daemon_recovery_rejects_conflicting_live_descendants() {
        for ambiguous in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let socket = directory.path().join("daemon.sock");
            let owner = proof("live");
            let original = session(directory.path(), &owner);
            let mut descendant = session(directory.path(), &owner);
            descendant.recovery_origin = Some(original.id);
            if !ambiguous {
                descendant
                    .launch
                    .arguments
                    .push("--different-command".into());
            }
            let mut descriptor =
                TerminalDescriptor::relaunchable(descendant.id, descendant.launch.clone(), None);
            descriptor.session = descendant;
            let mut terminals = vec![descriptor.clone()];
            if ambiguous {
                descriptor.session.id = crate::model::TerminalId::new();
                terminals.push(descriptor);
            }
            let server = discovery(&socket, owner, terminals, 0);
            let error = reconcile_at(original, true, &socket, directory.path())
                .err()
                .unwrap();
            server.join().unwrap();
            assert!(error.contains(if ambiguous {
                "multiple live terminals"
            } else {
                "command or conversation differs"
            }));
        }
    }

    #[test]
    fn committed_upgrade_lineage_adopts_restored_process_without_replaying() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let owner = proof("upgraded");
        let original = session(directory.path(), &proof("old"));
        let _lease = lease(directory.path(), &owner);
        let mut restored = session(directory.path(), &owner);
        restored.id = original.id;
        restored.launch.working_directory = directory.path().join("current-directory");
        let mut descriptor =
            TerminalDescriptor::relaunchable(restored.id, restored.launch.clone(), None);
        descriptor.session = restored.clone();
        let mut intermediate = original.clone();
        intermediate.continuity = session(directory.path(), &proof("intermediate")).continuity;
        descriptor.upgrade_sources = vec![original.clone(), intermediate];
        let server = discovery(&socket, owner.clone(), vec![descriptor], 1);
        let recovered = reconcile_at(original, false, &socket, directory.path()).unwrap();
        server.join().unwrap();
        assert_eq!(recovered.session, restored);
        assert_eq!(recovered.expected_host, Some(owner));
    }

    /// A daemon still restoring lists what it restored, so Retry adopts it
    /// there without waiting for the rest.
    #[test]
    fn a_retry_adopts_a_restored_lineage_while_the_daemon_is_still_restoring() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let owner = proof("upgraded");
        let original = session(directory.path(), &proof("old"));
        let _lease = lease(directory.path(), &owner);
        let mut restored = session(directory.path(), &owner);
        restored.id = original.id;
        let mut descriptor =
            TerminalDescriptor::relaunchable(restored.id, restored.launch.clone(), None);
        descriptor.session = restored.clone();
        descriptor.upgrade_sources = vec![original.clone()];
        let server = discovery_in(
            &socket,
            owner.clone(),
            vec![descriptor],
            1,
            crate::terminal::ipc::StartupState::Restoring { awaiting: 1 },
        );
        let recovered = reconcile_at(original, true, &socket, directory.path()).unwrap();
        server.join().unwrap();
        assert_eq!(recovered.session, restored);
        assert_eq!(recovered.expected_host, Some(owner));
    }

    #[test]
    fn completed_holder_lineage_attaches_the_result_instead_of_replaying_the_recipe() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let owner = proof("replacement");
        let original = session(directory.path(), &proof("old"));
        let _lease = lease(directory.path(), &owner);
        let mut descriptor =
            TerminalDescriptor::relaunchable(original.id, original.launch.clone(), None);
        descriptor.upgrade_sources = vec![original.clone()];
        // The final worker grid may precede the asynchronously delivered exit
        // event. Its completed descriptor still authorizes attachment only.
        let server = discovery(&socket, owner.clone(), vec![descriptor], 1);
        let recovered = reconcile_at(original, false, &socket, directory.path()).unwrap();
        server.join().unwrap();
        assert!(recovered.attach_completed);
        assert_eq!(recovered.expected_host, Some(owner));
    }

    #[test]
    fn saved_agent_adopts_a_live_descendant_after_multiple_handoffs() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let owner = proof("latest");
        let mut original = session(directory.path(), &proof("old"));
        original.launch.program = "omp".into();
        original.launch.arguments = vec![
            "--resume".into(),
            "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".into(),
        ];
        let mut descendant = session(directory.path(), &owner);
        descendant.recovery_origin = Some(original.id);
        descendant.launch = original.launch.clone();
        let mut descriptor =
            TerminalDescriptor::relaunchable(descendant.id, descendant.launch.clone(), None);
        descriptor.session = descendant.clone();
        // The latest upgrade receipt knows only its immediate predecessor.
        descriptor.upgrade_sources = vec![session(directory.path(), &proof("intermediate"))];
        let _lease = lease(directory.path(), &owner);
        let server = discovery(&socket, owner.clone(), vec![descriptor], 1);
        let recovered = reconcile_at(original, false, &socket, directory.path()).unwrap();
        server.join().unwrap();
        assert_eq!(recovered.session, descendant);
        assert_eq!(recovered.expected_host, Some(owner));
    }

    #[test]
    fn recognition_only_hint_on_either_side_blocks_stale_resume_lineage() {
        let directory = tempfile::tempdir().unwrap();
        let old = proof("old");
        let current = proof("current");
        let mut saved = session(directory.path(), &old);
        saved.launch.program = "claude".into();
        let observed = saved.launch.clone();
        let hint = crate::model::agent_recovery::observed_hint_from_launch(&observed).unwrap();
        saved.launch.arguments = vec![
            "--resume".into(),
            "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".into(),
        ];
        let mut descendant = session(directory.path(), &current);
        descendant.recovery_origin = Some(saved.id);
        descendant.launch = saved.launch.clone();

        for (saved_hint, hosted_hint) in [(true, false), (false, true)] {
            saved.resume_hint = saved_hint.then(|| hint.clone());
            descendant.resume_hint = hosted_hint.then(|| hint.clone());
            let mut descriptor =
                TerminalDescriptor::relaunchable(descendant.id, descendant.launch.clone(), None);
            descriptor.session = descendant.clone();
            let result =
                adoptable_lineage(&saved, &old, &current, std::slice::from_ref(&descriptor));
            assert!(
                matches!(result, Err(detail) if detail.contains("shares this recovery lineage")),
                "the unconfirmed conversation must preserve the live descendant: {result:?}"
            );
        }
    }

    #[test]
    fn saved_shell_adopts_a_live_descendant_after_multiple_handoffs() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let owner = proof("latest");
        let original = session(directory.path(), &proof("old"));
        let mut descendant = session(directory.path(), &owner);
        descendant.recovery_origin = Some(original.id);
        let mut descriptor =
            TerminalDescriptor::relaunchable(descendant.id, descendant.launch.clone(), None);
        descriptor.session = descendant.clone();
        let _lease = lease(directory.path(), &owner);
        let server = discovery(&socket, owner.clone(), vec![descriptor], 1);
        let recovered = reconcile_at(original, false, &socket, directory.path()).unwrap();
        server.join().unwrap();
        assert_eq!(recovered.session, descendant);
        assert_eq!(recovered.expected_host, Some(owner));
    }

    #[test]
    fn generic_agent_and_ambiguous_shell_hint_do_not_identify_a_descendant() {
        let directory = tempfile::tempdir().unwrap();
        let mut saved = session(directory.path(), &proof("old"));
        let mut hosted = session(directory.path(), &proof("latest"));
        hosted.recovery_origin = Some(saved.id);
        saved.launch.program = "claude".into();
        hosted.launch = saved.launch.clone();
        assert!(!same_recovery_content(&saved, &hosted));

        saved.launch.program = "/bin/sh".into();
        hosted.launch = saved.launch.clone();
        saved.resume_hint = Some("unconfirmed agent identity".into());
        assert!(!same_recovery_content(&saved, &hosted));
    }

    #[test]
    fn recovery_origin_without_the_exact_conversation_cannot_retarget_an_agent() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let owner = proof("latest");
        let mut original = session(directory.path(), &proof("old"));
        original.launch.program = "omp".into();
        original.launch.arguments = vec![
            "--resume".into(),
            "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".into(),
        ];
        let mut descendant = session(directory.path(), &owner);
        descendant.recovery_origin = Some(original.id);
        descendant.launch.program = "omp".into();
        descendant.launch.arguments = vec![
            "--resume".into(),
            "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb".into(),
        ];
        let mut descriptor =
            TerminalDescriptor::relaunchable(descendant.id, descendant.launch.clone(), None);
        descriptor.session = descendant;
        let _lease = lease(directory.path(), &owner);
        let server = discovery(&socket, owner, vec![descriptor], 0);
        let result = reconcile_at(original, false, &socket, directory.path());
        server.join().unwrap();
        assert!(result.err().unwrap().contains("conversation differs"));
    }

    #[test]
    fn upgrade_id_without_matching_source_proof_cannot_retarget_card() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let owner = proof("upgraded");
        let original = session(directory.path(), &proof("old"));
        let mut restored = session(directory.path(), &owner);
        restored.id = original.id;
        let mut wrong_source = session(directory.path(), &proof("unrelated"));
        wrong_source.id = original.id;
        let mut descriptor =
            TerminalDescriptor::relaunchable(restored.id, restored.launch.clone(), None);
        descriptor.session = restored;
        descriptor.upgrade_sources = vec![wrong_source];
        let server = discovery(&socket, owner, vec![descriptor], 0);
        assert!(reconcile_at(original, false, &socket, directory.path()).is_err());
        server.join().unwrap();
    }

    #[test]
    fn lost_spawn_reply_rediscovers_the_same_recovery_candidate() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let owner = proof("replacement");
        let original = session(directory.path(), &proof("old"));
        let _lease = lease(directory.path(), &owner);
        let server = discovery(&socket, owner.clone(), Vec::new(), 2);
        let planned = reconcile_at(original.clone(), false, &socket, directory.path()).unwrap();
        server.join().unwrap();
        let mut running = session(directory.path(), &owner);
        running.id = planned.session.id;
        drop(planned);
        fs::remove_file(&socket).unwrap();
        let mut descriptor =
            TerminalDescriptor::relaunchable(running.id, running.launch.clone(), None);
        descriptor.session = running.clone();
        let server = discovery(&socket, owner.clone(), vec![descriptor], 1);
        let recovered = reconcile_at(original, false, &socket, directory.path()).unwrap();
        server.join().unwrap();
        assert_eq!(recovered.session, running);
        assert_eq!(recovered.expected_host, Some(owner));
    }

    #[test]
    fn agent_without_exact_identity_reopens_its_resume_picker_not_its_shell() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let owner = proof("replacement");
        let mut original = session(directory.path(), &proof("old"));
        // The shell's argv names nothing; the observation saw Claude inside it
        // without establishing which conversation it held.
        let agent = LaunchRecipe {
            unset_environment: Default::default(),
            program: "claude".into(),
            arguments: vec![
                "--model".into(),
                "sonnet".into(),
                "--resume".into(),
                "12345678-1234-4234-8234-123456789abc".into(),
            ],
            working_directory: directory.path().to_owned(),
            environment: Default::default(),
        };
        original.resume_hint =
            Some(serde_json::json!({ "version": 2, "recipe": agent }).to_string());
        assert!(original.agent_resume_recipe().is_none());
        let _lease = lease(directory.path(), &owner);
        let server = discovery(&socket, owner.clone(), Vec::new(), 2);
        let recovered = reconcile_at(original.clone(), false, &socket, directory.path()).unwrap();
        server.join().unwrap();
        assert_eq!(recovered.session.launch.program, "claude");
        assert_eq!(
            recovered.session.launch.arguments,
            ["--model", "sonnet", "--resume"]
        );
        assert_eq!(recovered.session.resume_hint, None);
        assert_eq!(recovered.expected_host, Some(owner));
    }

    #[test]
    fn authenticated_exit_allows_only_explicit_relaunch() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let owner = proof("same-owner");
        let original = session(directory.path(), &owner);
        let _lease = lease(directory.path(), &owner);
        let descriptor =
            TerminalDescriptor::relaunchable(original.id, original.launch.clone(), None);
        let server = discovery(&socket, owner.clone(), vec![descriptor.clone()], 0);
        assert!(reconcile_at(original.clone(), false, &socket, directory.path()).is_err());
        server.join().unwrap();
        fs::remove_file(&socket).unwrap();
        let server = discovery(&socket, owner.clone(), vec![descriptor], 2);
        let recovered = reconcile_at(original.clone(), true, &socket, directory.path()).unwrap();
        server.join().unwrap();
        assert_ne!(recovered.session.id, original.id);
        assert_eq!(recovered.session.launch, original.launch);
        assert_eq!(recovered.expected_host, Some(owner));
    }

    #[test]
    fn replacement_cannot_adopt_a_matching_id_from_another_owner() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let original = session(directory.path(), &proof("old"));
        let mut descriptor =
            TerminalDescriptor::relaunchable(original.id, original.launch.clone(), None);
        descriptor.session = session(directory.path(), &proof("replacement"));
        descriptor.session.id = original.id;
        let server = discovery(&socket, proof("replacement"), vec![descriptor], 0);
        assert!(reconcile_at(original, false, &socket, directory.path()).is_err());
        server.join().unwrap();
    }

    #[test]
    fn socket_response_without_exclusive_ownership_cannot_authorize_relaunch() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let original = session(directory.path(), &proof("old"));
        let server = discovery(&socket, proof("replacement"), Vec::new(), 0);
        assert!(reconcile_at(original, false, &socket, directory.path()).is_err());
        server.join().unwrap();
    }

    #[test]
    fn a_replacement_records_its_transcript_under_its_own_identity() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let owner = proof("same-owner");
        let original = session(directory.path(), &owner);
        let _lease = lease(directory.path(), &owner);
        let descriptor =
            TerminalDescriptor::relaunchable(original.id, original.launch.clone(), None);
        let server = discovery(&socket, owner, vec![descriptor], 2);
        let recovered = reconcile_at(original.clone(), true, &socket, directory.path()).unwrap();
        server.join().unwrap();
        assert_ne!(recovered.session.id, original.id);
        assert!(recovered.session.transcript_path.is_some());
        assert_eq!(
            recovered.session.transcript_path,
            super::super::terminal_transcript_path(recovered.session.id)
        );
    }

    #[test]
    fn side_effecting_commands_require_explicit_retry() {
        let directory = tempfile::tempdir().unwrap();
        let mut original = session(directory.path(), &proof("old"));
        original.launch.arguments = vec!["-c".into(), "touch important-file".into()];
        assert!(crate::upgrade::recovery_plan(&original).is_err());
    }

    #[test]
    fn explicit_retry_replays_command_only_after_replacement_is_authenticated() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let mut original = session(directory.path(), &proof("old"));
        original.launch.arguments = vec!["-c".into(), "touch important-file".into()];
        let replacement_proof = proof("replacement");
        let _lease = lease(directory.path(), &replacement_proof);
        let server = discovery(&socket, replacement_proof.clone(), Vec::new(), 2);
        let recovered = reconcile_at(original.clone(), true, &socket, directory.path()).unwrap();
        server.join().unwrap();
        assert_eq!(recovered.session.launch, original.launch);
        assert_ne!(recovered.session.id, original.id);
        assert_eq!(recovered.expected_host, Some(replacement_proof));
    }

    /// Close points away from Retry here because Retry would start a second
    /// copy beside the process it can't see.
    #[test]
    fn retry_starts_nothing_beside_a_live_holder() {
        // The last is a replacement whose spawn reply was lost, with a holder of
        // its own.
        let cases: [fn(bool) -> Result<Option<i32>, String>; 3] = [
            |original| Ok(original.then_some(4242)),
            |original| {
                if original {
                    Err("the record can't be read".to_owned())
                } else {
                    Ok(None)
                }
            },
            |original| Ok((!original).then_some(4242)),
        ];
        for holder in cases {
            let directory = tempfile::tempdir().unwrap();
            let socket = directory.path().join("daemon.sock");
            let original = session(directory.path(), &proof("old"));
            let id = original.id;
            let replacement_proof = proof("replacement");
            let _lease = lease(directory.path(), &replacement_proof);
            let server = discovery(&socket, replacement_proof, Vec::new(), 1);
            let result =
                reconcile_with(original, true, &socket, directory.path(), |terminal, _| {
                    holder(terminal == id)
                });
            server.join().unwrap();
            assert!(result.is_err());
        }
    }

    /// A finished terminal's holder stays up to keep its output. The daemon lists
    /// that terminal as ready to run again, so its holder isn't a hidden process.
    #[test]
    fn retry_restarts_a_finished_terminal_the_daemon_lists_despite_its_holder() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let owner = proof("live");
        let original = session(directory.path(), &owner);
        let id = original.id;
        let listed = exited(id, &original.launch);
        let _lease = lease(directory.path(), &owner);
        let server = discovery(&socket, owner, vec![listed], 2);
        let recovered = reconcile_with(
            original,
            true,
            &socket,
            directory.path(),
            |terminal, kind| {
                Ok(
                    (terminal == id && kind == crate::daemon::holder_registry::Kind::Terminal)
                        .then_some(4242),
                )
            },
        );
        // Checked first: a refusal never makes the probes the server waits for.
        let recovered = recovered.unwrap();
        server.join().unwrap();
        assert_ne!(recovered.session.id, id);
    }

    /// A terminal handed over to another owner lists as ready to run again with
    /// no recorded exit, while its process is still running.
    #[test]
    fn retry_refuses_beside_the_holder_of_a_terminal_with_no_recorded_exit() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let owner = proof("live");
        let original = session(directory.path(), &owner);
        let id = original.id;
        let listed = TerminalDescriptor::relaunchable(id, original.launch.clone(), None);
        let _lease = lease(directory.path(), &owner);
        let server = discovery(&socket, owner, vec![listed], 1);
        let recovered = reconcile_with(original, true, &socket, directory.path(), |terminal, _| {
            Ok((terminal == id).then_some(4242))
        });
        server.join().unwrap();
        let Err(reason) = recovered else {
            panic!("nothing should start beside the holder");
        };
        assert!(reason.contains("process 4242"), "{reason}");
    }

    /// An unreadable holder record is unknown, and its OS error isn't for the reader.
    #[test]
    fn retry_says_plainly_when_it_cannot_read_a_holder_record() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let original = session(directory.path(), &proof("old"));
        let replacement_proof = proof("replacement");
        let _lease = lease(directory.path(), &replacement_proof);
        let server = discovery(&socket, replacement_proof, Vec::new(), 1);
        let recovered = reconcile_with(original, true, &socket, directory.path(), |_, _| {
            Err("Permission denied (os error 13)".to_owned())
        });
        server.join().unwrap();
        let Err(reason) = recovered else {
            panic!("an unreadable record is not an absent one");
        };
        assert!(is_retry_refusal(&reason), "{reason}");
        assert!(!reason.contains("os error"), "{reason}");
    }

    /// A completed terminal can still own a native provider, under the same ID.
    #[test]
    fn retry_refuses_beside_a_native_holder_of_a_terminal_that_exited() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let owner = proof("live");
        let original = session(directory.path(), &owner);
        let id = original.id;
        let listed = exited(id, &original.launch);
        let _lease = lease(directory.path(), &owner);
        let server = discovery(&socket, owner, vec![listed], 1);
        let recovered = reconcile_with(
            original,
            true,
            &socket,
            directory.path(),
            |terminal, kind| {
                Ok(
                    (terminal == id && kind == crate::daemon::holder_registry::Kind::Native)
                        .then_some(4242),
                )
            },
        );
        server.join().unwrap();
        let Err(reason) = recovered else {
            panic!("nothing should start beside the holder");
        };
        assert!(reason.contains("process 4242"), "{reason}");
    }

    /// A terminal listed with no exit was handed over and may still be running in
    /// its holder, so only a recorded exit lets Retry pass over that holder.
    #[test]
    fn retry_refuses_beside_the_holder_of_a_terminal_listed_without_an_exit() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let owner = proof("live");
        let original = session(directory.path(), &owner);
        let id = original.id;
        let listed = TerminalDescriptor::relaunchable(id, original.launch.clone(), None);
        assert!(matches!(
            listed.session.continuity,
            TerminalContinuity::RelaunchAvailable {
                last_exit: None,
                ..
            }
        ));
        let _lease = lease(directory.path(), &owner);
        let server = discovery(&socket, owner, vec![listed], 1);
        let recovered = reconcile_with(
            original,
            true,
            &socket,
            directory.path(),
            |terminal, kind| {
                Ok(
                    (terminal == id && kind == crate::daemon::holder_registry::Kind::Terminal)
                        .then_some(4242),
                )
            },
        );
        server.join().unwrap();
        let Err(reason) = recovered else {
            panic!("nothing should start beside the holder");
        };
        assert!(reason.contains("process 4242"), "{reason}");
    }

    /// The refusal is shown on the pane, so it names the process to stop and not
    /// the identifiers behind it.
    #[test]
    fn retry_refuses_beside_a_marked_process_in_words_a_reader_can_act_on() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let original = session(directory.path(), &proof("old"));
        let id = original.id;
        let process = directory.path().join("42");
        fs::create_dir(&process).unwrap();
        fs::write(process.join("stat"), b"42 (sleep) S 1 42 42").unwrap();
        fs::write(process.join("cmdline"), b"/bin/sleep\0").unwrap();
        fs::write(
            process.join("environ"),
            format!("CAGENTS_TERMINAL_ID={id}\0"),
        )
        .unwrap();
        std::os::unix::fs::symlink(directory.path(), process.join("cwd")).unwrap();
        let replacement_proof = proof("replacement");
        let _lease = lease(directory.path(), &replacement_proof);
        let server = discovery(&socket, replacement_proof, Vec::new(), 1);
        let error = reconcile_at(original, true, &socket, directory.path())
            .err()
            .unwrap();
        server.join().unwrap();
        assert!(is_retry_refusal(&error), "{error}");
        assert!(error.contains("PID 42"), "{error}");
        assert!(!error.contains(&id.to_string()), "{error}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn retry_refuses_beside_a_live_darwin_conversation_writer() {
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let executable = directory.path().join("codex");
        fs::copy("/bin/bash", &executable).unwrap();
        fs::write(
            directory.path().join("resume"),
            b"printf '%s\\n' \"$$\" > \"$2\"\nIFS= read -r barrier\n",
        )
        .unwrap();
        let marker = directory.path().join("writer.pid");
        let mut original = session(directory.path(), &proof("old"));
        let conversation = uuid::Uuid::new_v4().to_string();
        original.launch.program = "codex".into();
        original.launch.arguments = vec!["resume".into(), conversation.clone()];

        // The scripted replacement serves in this test process. Let the
        // writer outlive its short-lived launcher so it is outside that
        // replacement's process tree. Its inherited stdin owns its lifetime.
        let mut launcher = Command::new("/usr/bin/python3")
            .current_dir(directory.path())
            .arg("-c")
            .arg(
                r#"import os, sys
if os.fork():
    os._exit(0)
os.setsid()
os.execl(sys.argv[1], 'codex', 'resume', sys.argv[2], sys.argv[3])
"#,
            )
            .arg(executable)
            .arg(conversation)
            .arg(&marker)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let writer_input = launcher.stdin.take().unwrap();
        assert!(launcher.wait().unwrap().success());
        let deadline = Instant::now() + Duration::from_secs(5);
        let pid = loop {
            if let Some(pid) = fs::read_to_string(&marker)
                .ok()
                .and_then(|text| text.trim().parse().ok())
            {
                break pid;
            }
            assert!(Instant::now() < deadline, "writer did not start");
            std::thread::sleep(Duration::from_millis(10));
        };
        let writer = crate::daemon::PinnedProcess::open(pid).unwrap();

        let replacement_proof = proof("replacement");
        let _lease = lease(directory.path(), &replacement_proof);
        let server = discovery(&socket, replacement_proof, Vec::new(), 1);
        let error = reconcile_at(original, true, &socket, Path::new("/proc"))
            .err()
            .unwrap();
        server.join().unwrap();
        assert!(is_retry_refusal(&error), "{error}");
        assert!(error.contains(&format!("PID {pid}")), "{error}");
        assert!(!writer.exited().unwrap());
        drop(writer_input);
    }

    /// A process that stays unreadable is unknown, and the reader gets words about
    /// what to do, not the scan's own error.
    #[test]
    fn retry_says_plainly_when_it_cannot_check_every_process() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let original = session(directory.path(), &proof("old"));
        let process = directory.path().join("42");
        fs::create_dir(&process).unwrap();
        fs::write(process.join("stat"), b"42 (sleep) R 1 42 42").unwrap();
        fs::write(process.join("cmdline"), b"").unwrap();
        let replacement_proof = proof("replacement");
        let _lease = lease(directory.path(), &replacement_proof);
        let server = discovery(&socket, replacement_proof, Vec::new(), 1);
        let error = reconcile_at(original, true, &socket, directory.path())
            .err()
            .unwrap();
        server.join().unwrap();
        assert!(is_retry_refusal(&error), "{error}");
        assert!(!error.contains("cannot inspect"), "{error}");
        assert!(!error.contains("42"), "{error}");
    }

    /// A process whose environment the kernel won't show, as for ssh-agent.
    /// Its PID is beyond any real one, so the user-manager check can't match it.
    fn unreadable_process(proc_root: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        let pid = u32::MAX - 1;
        let process = proc_root.join(pid.to_string());
        fs::create_dir(&process).unwrap();
        let mut fields = vec!["0"; 20];
        fields[0] = "S";
        fields[1] = "1";
        fields[19] = "100";
        let session = pid.to_string();
        fields[3] = &session;
        fs::write(
            process.join("stat"),
            format!("{pid} (ssh-agent) {}", fields.join(" ")),
        )
        .unwrap();
        fs::write(process.join("comm"), b"ssh-agent\n").unwrap();
        fs::write(process.join("cmdline"), b"ssh-agent\0").unwrap();
        fs::write(process.join("environ"), b"PATH=/bin\0").unwrap();
        fs::set_permissions(process.join("environ"), fs::Permissions::from_mode(0o000)).unwrap();
        assert!(fs::read(process.join("environ")).is_err());
        pid
    }

    /// #2365: a process Cagents can't read lasts as long as the login, so the
    /// refusal names it and says what changes the answer, not "in a moment".
    #[test]
    fn retry_names_the_process_it_cannot_read() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let original = session(directory.path(), &proof("old"));
        let pid = unreadable_process(directory.path());
        let replacement_proof = proof("replacement");
        let _lease = lease(directory.path(), &replacement_proof);
        let server = discovery(&socket, replacement_proof, Vec::new(), 1);
        let error = reconcile_at(original, true, &socket, directory.path())
            .err()
            .unwrap();
        server.join().unwrap();
        assert!(is_retry_refusal(&error), "{error}");
        assert!(error.contains(&format!("ssh-agent (PID {pid})")), "{error}");
        assert!(!error.contains("in a moment"), "{error}");
        assert!(error.contains("Retry works once it exits"), "{error}");
        assert!(error.contains("use Close"), "{error}");
        assert_eq!(error.matches("ssh-agent").count(), 1, "named once: {error}");
    }

    /// Close names what it couldn't read, and closes beside exactly those once
    /// the person chooses to leave them running. Nothing is signaled either way.
    #[test]
    fn close_can_leave_running_only_the_processes_it_named() {
        let directory = tempfile::tempdir().unwrap();
        let saved = session(directory.path(), &proof("before-restart"));
        let pid = unreadable_process(directory.path());
        let attempt = |name: &str, owner_probes, leave: &[UnreadableProcess]| {
            let socket = directory.path().join(name);
            let current = proof("after-restart");
            // Each attempt is answered by a daemon of its own.
            match fs::remove_file(directory.path().join("cagentsd.lock")) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => panic!("{error}"),
                _ => {}
            }
            let _lease = lease(directory.path(), &current);
            let served = Inventory {
                owner_probes,
                ..Default::default()
            };
            let server = inventory(&socket, current, served);
            let result = prove_not_hosted_at(&saved, &socket, directory.path(), no_holder, leave);
            server.join().unwrap();
            result
        };
        let kept = attempt("first.sock", 1, &[]).unwrap_err();
        assert_eq!(
            kept.unreadable
                .iter()
                .map(|process| process.pid)
                .collect::<Vec<_>>(),
            [pid]
        );
        let reason = &kept.reason;
        assert!(
            reason.contains(&format!("ssh-agent (PID {pid})")),
            "{reason}"
        );
        assert!(reason.contains("Close anyway removes the pane"), "{reason}");
        assert!(reason.contains("won't stop or signal it"), "{reason}");
        assert!(reason.contains("no pane to show it"), "{reason}");
        assert_eq!(
            reason.matches("ssh-agent").count(),
            1,
            "named once: {reason}"
        );
        assert_eq!(attempt("second.sock", 2, &kept.unreadable), Ok(()));

        // A process that is this terminal's own still keeps the pane, and isn't
        // something Close may leave running.
        fs::create_dir(directory.path().join("4242")).unwrap();
        fs::write(
            directory.path().join("4242/stat"),
            "4242 (sh) S 1 4242 4242 0",
        )
        .unwrap();
        fs::write(directory.path().join("4242/cmdline"), "sh\0").unwrap();
        fs::write(
            directory.path().join("4242/environ"),
            format!("CAGENTS_TERMINAL_ID={}\0", saved.id),
        )
        .unwrap();
        let kept = attempt("third.sock", 1, &kept.unreadable).unwrap_err();
        assert!(kept.unreadable.is_empty());
        assert!(kept.reason.contains("PID 4242"), "{}", kept.reason);
        fs::remove_dir_all(directory.path().join("4242")).unwrap();

        // Without a start time, a PID could name a later process by the time
        // Close anyway runs, so it isn't offered: the button could never work.
        fs::write(
            directory.path().join(pid.to_string()).join("stat"),
            format!("{pid} (ssh-agent) S 1 {pid} {pid} 0"),
        )
        .unwrap();
        let kept = attempt("fourth.sock", 1, &[]).unwrap_err();
        assert!(kept.unreadable.is_empty());
        assert!(
            kept.reason.contains("Close the pane again once it exits"),
            "{}",
            kept.reason
        );
    }

    #[test]
    fn explicit_retry_does_not_override_missing_daemon_ownership() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let mut original = session(directory.path(), &proof("old"));
        original.launch.arguments = vec!["-c".into(), "touch important-file".into()];
        let server = discovery(&socket, proof("replacement"), Vec::new(), 0);
        let result = reconcile_at(original, true, &socket, directory.path());
        server.join().unwrap();
        assert!(
            result
                .err()
                .unwrap()
                .contains("cannot establish replacement daemon ownership")
        );
    }

    #[test]
    fn explicit_retry_does_not_override_uncertain_process_evidence() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let mut original = session(directory.path(), &proof("old"));
        original.launch.arguments = vec!["-c".into(), "touch important-file".into()];
        let replacement_proof = proof("replacement");
        let _lease = lease(directory.path(), &replacement_proof);
        let process = directory.path().join("42");
        fs::create_dir(&process).unwrap();
        fs::write(process.join("stat"), b"unknown process identity").unwrap();
        let server = discovery(&socket, replacement_proof, Vec::new(), 1);
        let result = reconcile_at(original, true, &socket, directory.path());
        server.join().unwrap();
        assert!(
            result
                .err()
                .unwrap()
                .contains("couldn't check every running process")
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn orphaned_terminal_process_blocks_recovery_without_being_killed() {
        use std::io::Read;
        use std::process::Stdio;

        // This fixture links a real Linux procfs entry into the synthetic
        // census. The planted-marker and unreadable-census tests below also
        // run where process entries are not available through procfs.
        let directory = tempfile::tempdir().unwrap();
        let original = session(directory.path(), &proof("old"));
        for marker in [
            None,
            Some(recovery_terminal_id(original.id, &proof("intermediate")).to_string()),
        ] {
            let mut command = std::process::Command::new("/bin/sh");
            command
                // Publish readiness from the executed child before scanning its
                // proc files. Keep it alive on an open input pipe: neither a
                // scheduling delay nor the suite's duration ends the fixture.
                .args(["-c", "printf ready; read -r release"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .current_dir(directory.path())
                .env("CAGENTS_RECOVERY_ORIGIN", original.id.to_string())
                .env("TERM_PROGRAM", "cagents");
            if let Some(marker) = marker {
                command.env("CAGENTS_TERMINAL_ID", marker);
            } else {
                command.env_remove("CAGENTS_TERMINAL_ID");
            }
            let mut child = command.spawn().unwrap();
            let mut ready = [0; 5];
            child.stdout.take().unwrap().read_exact(&mut ready).unwrap();
            assert_eq!(&ready, b"ready");
            std::os::unix::fs::symlink(
                format!("/proc/{}", child.id()),
                directory.path().join(child.id().to_string()),
            )
            .unwrap();
            let result = ensure_no_surviving_process(&original, u32::MAX, directory.path());
            let alive = child.try_wait().unwrap().is_none();
            child.kill().unwrap();
            child.wait().unwrap();
            assert!(result.is_err());
            assert!(alive, "discovery must never signal an existing process");
            fs::remove_file(directory.path().join(child.id().to_string())).unwrap();
        }
    }

    #[test]
    fn incomplete_process_evidence_does_not_authorize_recovery() {
        let directory = tempfile::tempdir().unwrap();
        let pid_directory = directory.path().join("42");
        fs::create_dir(&pid_directory).unwrap();
        fs::write(pid_directory.join("stat"), b"unreadable process identity").unwrap();
        let launch = LaunchRecipe::shell(directory.path().to_owned()).unwrap();
        let session = TerminalSession {
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            id: crate::model::TerminalId::new(),
            launch: launch.clone(),
            transcript_path: None,
            resume_hint: None,
            continuity: crate::model::TerminalContinuity::RelaunchAvailable {
                recipe: launch,
                last_exit: None,
            },
        };
        assert!(ensure_no_surviving_process(&session, u32::MAX, directory.path()).is_err());
    }

    #[test]
    fn exact_terminal_marker_protects_a_survivor_after_directory_change() {
        let directory = tempfile::tempdir().unwrap();
        let launch = LaunchRecipe::shell(directory.path().join("old-directory")).unwrap();
        let session = TerminalSession {
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            id: crate::model::TerminalId::new(),
            launch: launch.clone(),
            transcript_path: None,
            resume_hint: None,
            continuity: crate::model::TerminalContinuity::RelaunchAvailable {
                recipe: launch,
                last_exit: None,
            },
        };
        let process = directory.path().join("42");
        fs::create_dir(&process).unwrap();
        fs::write(process.join("stat"), b"42 (sleep) S 1 42 42").unwrap();
        fs::write(process.join("cmdline"), b"/bin/sleep\0").unwrap();
        fs::write(process.join("environ"), b"PATH=/bin\0").unwrap();
        std::os::unix::fs::symlink(directory.path(), process.join("cwd")).unwrap();
        assert!(ensure_no_surviving_process(&session, u32::MAX, directory.path()).is_ok());
        fs::write(
            process.join("environ"),
            format!("CAGENTS_TERMINAL_ID={}\0", session.id),
        )
        .unwrap();
        assert!(ensure_no_surviving_process(&session, u32::MAX, directory.path()).is_err());
    }

    #[test]
    fn distinct_cards_cannot_resume_the_same_hosted_conversation_with_different_flags() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        let mut original = session(directory.path(), &proof("old"));
        original.launch.program = "codex".into();
        original.launch.arguments = vec![
            "resume".into(),
            id.into(),
            "--model".into(),
            "old-model".into(),
        ];
        let mut hosted = session(directory.path(), &proof("replacement"));
        hosted.launch.program = "/usr/bin/codex".into();
        hosted.launch.arguments = vec![
            "resume".into(),
            id.to_uppercase(),
            "--model".into(),
            "new-model".into(),
        ];
        let mut descriptor =
            TerminalDescriptor::relaunchable(hosted.id, hosted.launch.clone(), None);
        descriptor.session = hosted;
        let _lease = lease(directory.path(), &proof("replacement"));
        let server = discovery(&socket, proof("replacement"), vec![descriptor], 1);
        let result = reconcile_at(original, true, &socket, directory.path());
        server.join().unwrap();
        assert!(
            result
                .err()
                .unwrap()
                .contains("conversation is already hosted")
        );
    }

    #[test]
    fn unrelated_uuid_shaped_flags_do_not_identify_a_hosted_conversation() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        let other_id = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
        let mut original = session(directory.path(), &proof("old"));
        original.launch.program = "codex".into();
        original.launch.arguments = vec!["resume".into(), id.into()];
        let replacement_proof = proof("replacement");
        let mut hosted = session(directory.path(), &replacement_proof);
        hosted.launch.program = "codex".into();
        hosted.launch.arguments = vec![
            "resume".into(),
            other_id.into(),
            "--model".into(),
            id.into(),
        ];
        let mut descriptor =
            TerminalDescriptor::relaunchable(hosted.id, hosted.launch.clone(), None);
        descriptor.session = hosted;
        let _lease = lease(directory.path(), &replacement_proof);
        let server = discovery(&socket, replacement_proof, vec![descriptor], 2);
        let recovered = reconcile_at(original.clone(), false, &socket, directory.path()).unwrap();
        server.join().unwrap();
        assert_eq!(
            recovered.session.agent_resume_recipe(),
            original.agent_resume_recipe()
        );
        assert_ne!(recovered.session.id, original.id);
    }

    #[test]
    fn exact_omp_session_filepath_protects_an_orphan_writer() {
        let directory = tempfile::tempdir().unwrap();
        let id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        let mut original = session(directory.path(), &proof("old"));
        original.launch.program = "omp".into();
        original.launch.arguments = vec!["--resume".into(), id.into()];
        let process = directory.path().join("42");
        fs::create_dir(&process).unwrap();
        fs::write(process.join("stat"), b"42 (omp) S 1").unwrap();
        fs::write(
            process.join("cmdline"),
            format!("omp\0--session\0/tmp/2026-09-09_{id}.jsonl\0"),
        )
        .unwrap();
        std::os::unix::fs::symlink("/usr/bin/omp", process.join("exe")).unwrap();
        let result = ensure_no_surviving_process(&original, u32::MAX, directory.path());
        assert!(
            result
                .unwrap_err()
                .contains("agent session still has a live process (42)")
        );
    }

    /// What a Close proof sees. It only ever reads: Spawn, Attach, Input or any
    /// close request panics here instead.
    #[derive(Default)]
    struct Inventory {
        terminals: Vec<TerminalDescriptor>,
        chats: Vec<crate::chat::Session>,
        agents: Vec<crate::agent_execution::Agent>,
        /// A daemon in startup recovery answers inventory reads but not this.
        recovery_only: bool,
        /// A daemon whose startup failed and kept original ownership, which
        /// waiting doesn't resolve.
        retained: Option<String>,
        /// What it lists once it has answered that it is ready.
        listed_once_ready: Option<Vec<TerminalDescriptor>>,
        /// Owner authentication connects once before and once after the scan.
        owner_probes: usize,
        /// How a pane's Close of a conversation it hosts no longer is
        /// answered: accepted, which closes its agents, or refused with this.
        retained_close: Option<Result<(), String>>,
    }

    fn inventory(
        socket: &Path,
        proof: HostSessionProof,
        mut inventory: Inventory,
    ) -> thread::JoinHandle<()> {
        let listener = UnixListener::bind(socket).unwrap();
        thread::spawn(move || {
            let mut stream = accept_within(&listener);
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            while let Some(request) = read_frame::<ClientEnvelope>(&mut stream).unwrap() {
                let message = match request.request {
                    ClientRequest::BuildInfo if inventory.recovery_only => {
                        ServerMessage::Error(crate::terminal::ipc::ProtocolError::new(
                            crate::terminal::ipc::ProtocolErrorCode::TerminalUnavailable,
                            "Startup recovery retained original ownership",
                            false,
                        ))
                    }
                    ClientRequest::ChatCloseRetained { .. } => {
                        match inventory
                            .retained_close
                            .take()
                            .expect("a Close proof closed a conversation")
                        {
                            Ok(()) => {
                                for agent in &mut inventory.agents {
                                    agent.closed = true;
                                }
                                ServerMessage::Response {
                                    response: ServerResponse::Accepted,
                                }
                            }
                            Err(refusal) => {
                                ServerMessage::Error(crate::terminal::ipc::ProtocolError::new(
                                    crate::terminal::ipc::ProtocolErrorCode::TerminalUnavailable,
                                    refusal,
                                    true,
                                ))
                            }
                        }
                    }
                    other => ServerMessage::Response {
                        response: match other {
                            ClientRequest::Connect { .. } => ServerResponse::Connected {
                                proof: proof.clone(),
                                resumed: Vec::new(),
                            },
                            ClientRequest::BuildInfo => ServerResponse::BuildInfo {
                                version: "fixture".into(),
                            },
                            ClientRequest::StartupState => {
                                use crate::terminal::ipc::StartupState;
                                ServerResponse::StartupState(if inventory.recovery_only {
                                    StartupState::Restoring { awaiting: 1 }
                                } else if let Some(detail) = inventory.retained.clone() {
                                    StartupState::Retained { detail }
                                } else {
                                    if let Some(listed) = inventory.listed_once_ready.take() {
                                        inventory.terminals = listed;
                                    }
                                    StartupState::Ready
                                })
                            }
                            // A daemon lists in identity order.
                            ClientRequest::ListPage { after: None } => ServerResponse::ListedPage {
                                terminals: {
                                    let mut terminals = inventory.terminals.clone();
                                    terminals.sort_by_key(|terminal| terminal.session.id);
                                    terminals
                                },
                                complete: true,
                            },
                            ClientRequest::ChatList => ServerResponse::ChatListed {
                                sessions: inventory.chats.clone(),
                            },
                            ClientRequest::ReadWorkspaceMetadata {
                                query: crate::workspace_model::metadata::Query::Agents,
                            } => ServerResponse::WorkspaceMetadata(
                                crate::workspace_model::metadata::Reply::Agents {
                                    identity: uuid::Uuid::nil(),
                                    agents: inventory.agents.clone(),
                                },
                            ),
                            other => panic!("a Close proof sent {other:?}"),
                        },
                    },
                };
                write_frame(
                    &mut stream,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(request.request_id),
                        proof: proof.clone(),
                        message,
                    },
                )
                .unwrap();
            }
            for _ in 0..inventory.owner_probes {
                accept_within(&listener);
            }
        })
    }

    fn no_holder(_: crate::model::TerminalId) -> Result<Option<i32>, String> {
        Ok(None)
    }

    /// A fixture daemon at `socket`, connected as readiness connects it.
    fn ready_at(socket: &Path) -> Result<ReadyDaemon, String> {
        Ok(ReadyDaemon {
            socket: socket.to_owned(),
            client: ControlClient::connect(socket).map_err(|error| error.to_string())?,
        })
    }

    fn reconcile_at(
        session: TerminalSession,
        explicit_retry: bool,
        socket: &Path,
        proc_root: &Path,
    ) -> Result<RecoveredTerminal, String> {
        reconcile_with(session, explicit_retry, socket, proc_root, |_, _| Ok(None))
    }

    /// What a pane says Retry will do has to be what Retry does, so both get the
    /// same saved terminal and the same inventory.
    #[test]
    fn what_a_pane_says_is_what_retry_does() {
        use super::super::terminal_failure::{
            TERMINAL_DAEMON_RESTARTED, TERMINAL_MOVED, TERMINAL_NOT_HOSTED, TERMINAL_RETIRED,
            TERMINAL_SUPERSEDED, missing_terminal_message, missing_terminal_warning,
        };
        #[derive(Debug, PartialEq)]
        enum Press {
            Launches,
            Adopts,
            Refuses,
        }
        let held = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        let descendant = |directory: &Path, of: &TerminalSession, on: &HostSessionProof| {
            let mut live = session(directory, on);
            live.recovery_origin = Some(of.id);
            hosted(&live)
        };
        type Case<'a> = (
            &'static str,
            Press,
            bool,
            &'a dyn Fn(&Path) -> (TerminalSession, HostSessionProof, Vec<TerminalDescriptor>),
        );
        let cases: [Case; 6] = [
            (TERMINAL_NOT_HOSTED, Press::Launches, true, &|directory| {
                let saved = session(directory, &other_boot("old"));
                (saved, proof("current"), Vec::new())
            }),
            (
                TERMINAL_DAEMON_RESTARTED,
                Press::Launches,
                true,
                &|directory| {
                    (
                        session(directory, &proof("old")),
                        proof("current"),
                        Vec::new(),
                    )
                },
            ),
            (TERMINAL_RETIRED, Press::Refuses, true, &|directory| {
                (
                    session(directory, &proof("current")),
                    proof("current"),
                    Vec::new(),
                )
            }),
            (TERMINAL_MOVED, Press::Adopts, false, &|directory| {
                let saved = session(directory, &proof("current"));
                let live = descendant(directory, &saved, &proof("current"));
                (saved, proof("current"), vec![live])
            }),
            (TERMINAL_SUPERSEDED, Press::Refuses, true, &|directory| {
                let saved = session(directory, &proof("current"));
                let first = descendant(directory, &saved, &proof("current"));
                let second = descendant(directory, &saved, &proof("current"));
                (saved, proof("current"), vec![first, second])
            }),
            (TERMINAL_SUPERSEDED, Press::Refuses, true, &|directory| {
                let mut saved = session(directory, &proof("old"));
                saved.launch.program = "/usr/bin/codex".into();
                saved.launch.arguments = vec!["resume".into(), held.into()];
                let mut live = session(directory, &proof("current"));
                live.launch = saved.launch.clone();
                (saved, proof("current"), vec![hosted(&live)])
            }),
        ];
        for (message, press, warns, case) in cases {
            let directory = tempfile::tempdir().unwrap();
            let socket = directory.path().join("daemon.sock");
            let (saved, daemon, terminals) = case(directory.path());
            assert_eq!(
                missing_terminal_message(&saved, &daemon, &terminals),
                message
            );
            assert_eq!(
                missing_terminal_warning(message, &saved).is_some(),
                warns,
                "{message}"
            );
            let _lease = lease(directory.path(), &daemon);
            // A launch checks ownership twice and an adoption once. A refusal
            // that gets as far as the conversation has checked it once too.
            let probes = match (&press, terminals.len(), saved.launch.arguments.is_empty()) {
                (Press::Launches, _, _) => 2,
                (Press::Adopts, _, _) => 1,
                (Press::Refuses, _, false) => 1,
                (Press::Refuses, _, true) => 0,
            };
            let server = discovery(&socket, daemon.clone(), terminals, probes);
            let id = saved.id;
            let result = reconcile_at(saved, true, &socket, directory.path());
            server.join().unwrap();
            let actual = match result {
                Err(_) => Press::Refuses,
                Ok(recovered)
                    if recovered.session.recovery_origin == Some(id)
                        && matches!(
                            recovered.session.continuity,
                            TerminalContinuity::RelaunchAvailable { .. }
                        ) =>
                {
                    Press::Launches
                }
                Ok(_) => Press::Adopts,
            };
            assert_eq!(actual, press, "{message}");
        }
    }

    #[test]
    fn a_retry_with_no_proof_does_not_start_a_conversation_a_live_terminal_holds() {
        let id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        for held in [true, false] {
            let directory = tempfile::tempdir().unwrap();
            let socket = directory.path().join("daemon.sock");
            let daemon = proof("current");
            let mut saved = session(directory.path(), &daemon);
            saved.launch.program = "/usr/bin/codex".into();
            saved.launch.arguments = vec!["resume".into(), id.into()];
            saved.continuity = TerminalContinuity::RelaunchAvailable {
                recipe: saved.launch.clone(),
                last_exit: None,
            };
            let mut live = session(directory.path(), &daemon);
            if held {
                live.launch = saved.launch.clone();
            }
            let server = discovery(&socket, daemon, vec![hosted(&live)], 0);
            let result = reconcile_without_proof(saved, false, || ready_at(&socket));
            server.join().unwrap();
            assert_eq!(result.is_err(), held);
        }
        // A plain shell has no conversation to protect, so no daemon is asked.
        let directory = tempfile::tempdir().unwrap();
        let mut saved = session(directory.path(), &proof("current"));
        saved.continuity = TerminalContinuity::RelaunchAvailable {
            recipe: saved.launch.clone(),
            last_exit: None,
        };
        let result = reconcile_without_proof(saved, false, || panic!("no daemon is needed"));
        assert!(result.is_ok());
    }

    /// While the daemon restores, every path that would read its inventory or
    /// ask it to start something says so, rather than relaying its refusal of
    /// the request or concluding from a partial inventory. A daemon that
    /// refuses build information, as this one does while restoring, fails
    /// these if a path asks for that instead of its startup state.
    #[test]
    fn every_path_that_would_rely_on_a_restoring_daemon_says_it_is_restoring() {
        use super::super::terminal_failure::{TERMINAL_NOT_HOSTED, TERMINALS_RESTORING};
        let restoring = || Inventory {
            recovery_only: true,
            ..Default::default()
        };
        let ready = Inventory::default;
        let served = |directory: &Path, served: Inventory| {
            let socket = directory.join("daemon.sock");
            (inventory(&socket, proof("current"), served), socket)
        };
        let saved_shell = |directory: &Path, live: bool| {
            let mut saved = session(directory, &other_boot("old"));
            if !live {
                saved.continuity = TerminalContinuity::RelaunchAvailable {
                    recipe: saved.launch.clone(),
                    last_exit: None,
                };
            }
            saved
        };
        for (daemon, expected) in [
            (restoring(), TERMINALS_RESTORING),
            (ready(), TERMINAL_NOT_HOSTED),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let saved = saved_shell(directory.path(), true);
            let (server, socket) = served(directory.path(), daemon);
            let mut client = ControlClient::connect(&socket).unwrap();
            // A shared pane's open.
            assert_eq!(
                hosted_proving_absence(&saved, &mut client).map(|_| ()),
                Err(expected.into())
            );
            // An initial pane's attach at startup.
            assert_eq!(
                super::super::initial_terminal_from_daemon(&saved, &mut client),
                Err(expected.into())
            );
            drop(client);
            server.join().unwrap();
        }
        // Retry on a pane with a live proof, and on one without.
        for live in [true, false] {
            let directory = tempfile::tempdir().unwrap();
            let saved = saved_shell(directory.path(), live);
            let (server, socket) = served(directory.path(), restoring());
            let result = if live {
                reconcile_at(saved, true, &socket, directory.path())
            } else {
                reconcile_without_proof(saved, true, || ready_at(&socket))
            };
            server.join().unwrap();
            assert_eq!(
                result.err(),
                Some(TERMINALS_RESTORING.to_owned()),
                "live {live}"
            );
        }
        // A restoring daemon still lists and attaches, so a press reaches a
        // terminal it lists without waiting for the restore to finish.
        let directory = tempfile::tempdir().unwrap();
        let saved = session(directory.path(), &proof("current"));
        let (server, socket) = served(
            directory.path(),
            Inventory {
                terminals: vec![hosted(&saved)],
                ..restoring()
            },
        );
        let result = reconcile_at(saved.clone(), true, &socket, directory.path());
        server.join().unwrap();
        let recovered = result.unwrap();
        assert_eq!(recovered.session.id, saved.id);
        assert!(!recovered.attach_completed);
        // A retained daemon also lists and attaches, so the same press reaches
        // a listed terminal, and one it doesn't list keeps that daemon's detail.
        for listed in [true, false] {
            let directory = tempfile::tempdir().unwrap();
            let saved = session(directory.path(), &proof("current"));
            let (server, socket) = served(
                directory.path(),
                Inventory {
                    terminals: if listed {
                        vec![hosted(&saved)]
                    } else {
                        Vec::new()
                    },
                    retained: Some("holder 7 did not answer".into()),
                    ..Default::default()
                },
            );
            let result = reconcile_at(saved.clone(), true, &socket, directory.path());
            server.join().unwrap();
            match result {
                Ok(recovered) => {
                    assert!(listed);
                    assert_eq!(recovered.session.id, saved.id);
                }
                Err(refusal) => {
                    assert!(!listed);
                    assert!(refusal.contains("holder 7 did not answer"), "{refusal}");
                }
            }
        }
        // A terminal listed only once the daemon is ready is reached from
        // the inventory read after it answered.
        let directory = tempfile::tempdir().unwrap();
        let saved = session(directory.path(), &proof("current"));
        let (server, socket) = served(
            directory.path(),
            Inventory {
                listed_once_ready: Some(vec![hosted(&saved)]),
                ..Default::default()
            },
        );
        let result = reconcile_at(saved.clone(), true, &socket, directory.path());
        server.join().unwrap();
        assert_eq!(result.unwrap().session.id, saved.id);
        // Once restored, a Retry without a proof goes ahead.
        let directory = tempfile::tempdir().unwrap();
        let saved = saved_shell(directory.path(), false);
        let (server, socket) = served(directory.path(), ready());
        let result = reconcile_without_proof(saved, true, || ready_at(&socket));
        server.join().unwrap();
        assert!(result.is_ok());
    }

    #[test]
    fn a_partial_inventory_during_startup_does_not_prove_a_terminal_is_gone() {
        struct Daemon {
            ready: bool,
            before_ready: Vec<TerminalDescriptor>,
            after_ready: Vec<TerminalDescriptor>,
            admits: bool,
        }
        let list = |daemon: &mut Daemon| {
            Ok(if daemon.ready {
                daemon.after_ready.clone()
            } else {
                daemon.before_ready.clone()
            })
        };
        let ready = |daemon: &mut Daemon| {
            if daemon.admits {
                daemon.ready = true;
                Ok(())
            } else {
                Err("the daemon is still recovering".to_owned())
            }
        };
        let directory = tempfile::tempdir().unwrap();
        let saved = session(directory.path(), &proof("old"));
        let listed = hosted(&saved);
        // Listed at once: attach without asking anything more.
        let mut daemon = Daemon {
            ready: false,
            before_ready: vec![listed.clone()],
            after_ready: Vec::new(),
            admits: false,
        };
        let found = inventory_proving_absence(&saved, &mut daemon, list, ready).unwrap();
        assert_eq!(found.len(), 1);
        assert!(!daemon.ready);
        // Listed only once startup finished: that second inventory decides.
        let mut daemon = Daemon {
            ready: false,
            before_ready: Vec::new(),
            after_ready: vec![listed],
            admits: true,
        };
        let found = inventory_proving_absence(&saved, &mut daemon, list, ready).unwrap();
        assert_eq!(found.len(), 1);
        // Still starting up: no answer, rather than an absence.
        let mut daemon = Daemon {
            ready: false,
            before_ready: Vec::new(),
            after_ready: Vec::new(),
            admits: false,
        };
        assert!(inventory_proving_absence(&saved, &mut daemon, list, ready).is_err());
    }

    #[test]
    fn only_a_ready_daemon_can_show_that_a_terminal_is_gone() {
        use crate::terminal::ipc::StartupState;
        assert_eq!(admitted(StartupState::Ready), Ok(()));
        // Restoring ends on its own, so the pane says that in its own words.
        assert_eq!(
            admitted(StartupState::Restoring { awaiting: 2 }),
            Err(super::super::terminal_failure::TERMINALS_RESTORING.to_owned())
        );
        // A retained failure doesn't, so its detail is kept.
        let retained = admitted(StartupState::Retained {
            detail: "holder 7 did not answer".into(),
        })
        .unwrap_err();
        assert!(retained.contains("holder 7 did not answer"), "{retained}");
    }

    fn other_boot(incarnation: &str) -> HostSessionProof {
        HostSessionProof {
            boot_id: crate::model::BootId::new("a-previous-boot"),
            ..proof(incarnation)
        }
    }

    fn exited(id: crate::model::TerminalId, launch: &LaunchRecipe) -> TerminalDescriptor {
        let mut listed = TerminalDescriptor::relaunchable(id, launch.clone(), None);
        listed.session.continuity = TerminalContinuity::RelaunchAvailable {
            recipe: launch.clone(),
            last_exit: Some(crate::model::TerminalExit {
                code: Some(0),
                signal: None,
                occurred_at_unix_ms: 1,
            }),
        };
        listed
    }

    fn descriptor(session: &TerminalSession) -> TerminalDescriptor {
        let mut descriptor =
            TerminalDescriptor::relaunchable(session.id, session.launch.clone(), None);
        descriptor.session = session.clone();
        descriptor
    }

    /// One process outside the daemon's tree that carries this marker.
    fn process_with(proc_root: &Path, marker: String) {
        let process = proc_root.join("4242");
        fs::create_dir(&process).unwrap();
        fs::write(process.join("stat"), "4242 (sh) S 1 4242 4242 0").unwrap();
        fs::write(process.join("cmdline"), "sh\0").unwrap();
        fs::write(process.join("environ"), format!("{marker}\0")).unwrap();
    }

    /// Serves `served`, and returns what a Close proof says about `saved`.
    fn prove(
        saved: &TerminalSession,
        current: HostSessionProof,
        served: Inventory,
        proc_root: &Path,
    ) -> Result<(), String> {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let _lease = lease(directory.path(), &current);
        let server = inventory(&socket, current, served);
        let result = prove_not_hosted_at(saved, &socket, proc_root, no_holder, &[])
            .map_err(|kept| kept.reason);
        server.join().unwrap();
        result
    }

    #[test]
    fn a_completed_source_can_prove_absence_but_still_checks_surviving_descendants() {
        for survivor in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let mut saved = session(directory.path(), &proof("old"));
            saved.continuity = crate::model::TerminalContinuity::Exited {
                last_exit: crate::model::TerminalExit {
                    code: Some(0),
                    signal: None,
                    occurred_at_unix_ms: 1,
                },
            };
            if survivor {
                process_with(
                    directory.path(),
                    format!("CAGENTS_TERMINAL_ID={}", saved.id),
                );
            }
            let result = prove(
                &saved,
                proof("current"),
                Inventory {
                    owner_probes: if survivor { 1 } else { 2 },
                    ..Default::default()
                },
                directory.path(),
            );
            if survivor {
                assert!(result.unwrap_err().contains("4242"));
            } else {
                assert_eq!(result, Ok(()));
            }
        }
    }

    #[test]
    fn a_reboot_proves_an_unlisted_terminal_gone() {
        let directory = tempfile::tempdir().unwrap();
        let saved = session(directory.path(), &other_boot("old"));
        let served = Inventory {
            owner_probes: 2,
            ..Default::default()
        };
        assert_eq!(
            prove(&saved, proof("current"), served, directory.path()),
            Ok(())
        );
    }

    #[test]
    fn a_reboot_does_not_excuse_a_replacement_running_on_this_boot() {
        let directory = tempfile::tempdir().unwrap();
        let saved = session(directory.path(), &other_boot("old"));
        // Started on this boot, then lost by a daemon that didn't adopt it.
        process_with(
            directory.path(),
            format!("CAGENTS_RECOVERY_ORIGIN={}", saved.id),
        );
        let served = Inventory {
            owner_probes: 1,
            ..Default::default()
        };
        let refusal = prove(&saved, proof("current"), served, directory.path()).unwrap_err();
        assert!(refusal.contains("4242"), "{refusal}");
    }

    #[test]
    fn a_daemon_restart_on_the_same_boot_is_not_proof_while_a_process_survives() {
        let directory = tempfile::tempdir().unwrap();
        // New session and incarnation IDs, the same kernel boot.
        let saved = session(directory.path(), &proof("before-restart"));
        process_with(
            directory.path(),
            format!("CAGENTS_TERMINAL_ID={}", saved.id),
        );
        let current = proof("after-restart");
        assert_ne!(saved.continuity.live_proof().unwrap(), current);
        assert_eq!(
            saved.continuity.live_proof().unwrap().boot_id,
            current.boot_id
        );
        let served = Inventory {
            owner_probes: 1,
            ..Default::default()
        };
        let refusal = prove(&saved, current, served, directory.path()).unwrap_err();
        assert!(refusal.contains("PID 4242"), "{refusal}");
        assert!(refusal.contains("Stop it"), "{refusal}");
        assert!(!refusal.contains(&saved.id.to_string()), "{refusal}");
        assert!(!refusal.contains("automatic recovery"), "{refusal}");
    }

    /// The launch a recovery terminal saves: a named scope wrapping the provider.
    fn in_named_scope(saved: &mut TerminalSession) {
        saved.launch.program = "/usr/bin/systemd-run".into();
        saved.launch.arguments = [
            "--user",
            "--scope",
            "--quiet",
            "--unit=recovered-1",
            "--slice=app.slice",
            "env",
            "claude",
        ]
        .map(String::from)
        .into();
    }

    #[test]
    fn a_process_in_the_saved_scope_is_not_proof_even_with_its_markers_cleared() {
        let directory = tempfile::tempdir().unwrap();
        let mut saved = session(directory.path(), &proof("before-restart"));
        in_named_scope(&mut saved);
        process_with(directory.path(), "PATH=/usr/bin".into());
        fs::write(
            directory.path().join("4242/cgroup"),
            "0::/user.slice/app.slice/recovered-1.scope\n",
        )
        .unwrap();
        let served = Inventory {
            owner_probes: 1,
            ..Default::default()
        };
        fs::write(directory.path().join("4242/comm"), "claude\n").unwrap();
        let refusal = prove(&saved, proof("after-restart"), served, directory.path()).unwrap_err();
        assert!(refusal.starts_with("claude (PID 4242)"), "{refusal}");
        // The unit name is the only link here, and another launch can reuse it.
        assert!(refusal.contains("recovered-1"), "{refusal}");
        assert!(
            refusal.contains("If it came from this terminal"),
            "{refusal}"
        );
    }

    #[test]
    fn a_marked_process_in_the_saved_scope_is_named_as_this_terminals_own() {
        let directory = tempfile::tempdir().unwrap();
        let mut saved = session(directory.path(), &proof("before-restart"));
        in_named_scope(&mut saved);
        process_with(
            directory.path(),
            format!("CAGENTS_TERMINAL_ID={}", saved.id),
        );
        fs::write(
            directory.path().join("4242/cgroup"),
            "0::/user.slice/app.slice/recovered-1.scope\n",
        )
        .unwrap();
        let served = Inventory {
            owner_probes: 1,
            ..Default::default()
        };
        let refusal = prove(&saved, proof("after-restart"), served, directory.path()).unwrap_err();
        assert!(refusal.contains("started by this terminal"), "{refusal}");
        assert!(!refusal.contains("If it came from"), "{refusal}");
    }

    #[test]
    fn a_process_that_cannot_be_read_is_not_called_a_survivor() {
        let directory = tempfile::tempdir().unwrap();
        let saved = session(directory.path(), &proof("before-restart"));
        process_with(directory.path(), "PATH=/usr/bin".into());
        // An exec in progress briefly publishes no arguments.
        fs::write(directory.path().join("4242/cmdline"), "").unwrap();
        let served = Inventory {
            owner_probes: 1,
            ..Default::default()
        };
        let refusal = prove(&saved, proof("after-restart"), served, directory.path()).unwrap_err();
        assert!(refusal.contains("was kept"), "{refusal}");
        assert!(refusal.contains("in a moment"), "{refusal}");
        assert!(!refusal.contains("Stop"), "{refusal}");
    }

    #[test]
    fn a_process_in_another_scope_does_not_keep_a_scoped_pane() {
        let directory = tempfile::tempdir().unwrap();
        let mut saved = session(directory.path(), &proof("before-restart"));
        in_named_scope(&mut saved);
        process_with(directory.path(), "PATH=/usr/bin".into());
        fs::write(
            directory.path().join("4242/cgroup"),
            "0::/user.slice/app.slice/recovered-10.scope\n",
        )
        .unwrap();
        let served = Inventory {
            owner_probes: 2,
            ..Default::default()
        };
        assert_eq!(
            prove(&saved, proof("after-restart"), served, directory.path()),
            Ok(())
        );
    }

    #[test]
    fn a_daemon_restart_on_the_same_boot_proves_it_gone_once_nothing_survives() {
        let directory = tempfile::tempdir().unwrap();
        let saved = session(directory.path(), &proof("before-restart"));
        let served = Inventory {
            owner_probes: 2,
            ..Default::default()
        };
        assert_eq!(
            prove(&saved, proof("after-restart"), served, directory.path()),
            Ok(())
        );
    }

    #[test]
    fn an_unadopted_holder_is_not_proof_even_with_no_visible_marker() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let saved = session(directory.path(), &proof("before-restart"));
        let current = proof("after-restart");
        let id = saved.id;
        let _lease = lease(directory.path(), &current);
        let served = Inventory {
            owner_probes: 1,
            ..Default::default()
        };
        let server = inventory(&socket, current, served);
        let refusal = prove_not_hosted_at(
            &saved,
            &socket,
            directory.path(),
            |terminal| {
                assert_eq!(terminal, id);
                Ok(Some(4242))
            },
            &[],
        )
        .unwrap_err()
        .reason;
        server.join().unwrap();
        assert_eq!(refusal, unadopted_refusal(4242));

        // Unreadable holder evidence is unknown, not absent.
        let socket = directory.path().join("unreadable.sock");
        let served = Inventory {
            owner_probes: 1,
            ..Default::default()
        };
        let server = inventory(&socket, proof("after-restart"), served);
        let refusal = prove_not_hosted_at(
            &saved,
            &socket,
            directory.path(),
            |_| Err("unreadable".into()),
            &[],
        )
        .unwrap_err()
        .reason;
        server.join().unwrap();
        assert!(refusal.contains("can't confirm"), "{refusal}");
    }

    #[test]
    fn a_daemon_in_startup_recovery_cannot_prove_an_absence() {
        let directory = tempfile::tempdir().unwrap();
        let saved = session(directory.path(), &other_boot("old"));
        let served = Inventory {
            recovery_only: true,
            ..Default::default()
        };
        assert_eq!(
            prove(&saved, proof("current"), served, directory.path()),
            Err(UNREACHABLE.into())
        );
    }

    #[test]
    fn the_same_daemon_forgetting_a_terminal_still_needs_no_surviving_process() {
        let directory = tempfile::tempdir().unwrap();
        let owner = proof("same");
        let saved = session(directory.path(), &owner);
        process_with(
            directory.path(),
            format!("CAGENTS_TERMINAL_ID={}", saved.id),
        );
        let served = Inventory {
            owner_probes: 1,
            ..Default::default()
        };
        assert!(prove(&saved, owner, served, directory.path()).is_err());
    }

    #[test]
    fn any_listed_identity_keeps_the_pane_whatever_proof_or_boot_it_reports() {
        let directory = tempfile::tempdir().unwrap();
        let saved = session(directory.path(), &other_boot("old"));
        let served = Inventory {
            terminals: vec![descriptor(&saved)],
            ..Default::default()
        };
        assert_eq!(
            prove(&saved, proof("current"), served, directory.path()),
            Err(STILL_HOSTED.into())
        );
    }

    #[test]
    fn a_running_continuation_keeps_the_pane_across_a_reboot() {
        let current = proof("current");
        let directory = tempfile::tempdir().unwrap();
        let saved = session(directory.path(), &other_boot("old"));

        let mut upgraded = session(directory.path(), &current);
        upgraded.id = TerminalId::new();
        let mut handed_off = descriptor(&upgraded);
        handed_off.upgrade_sources = vec![saved.clone()];

        let mut replaced = session(directory.path(), &current);
        replaced.id = TerminalId::new();
        replaced.recovery_origin = Some(saved.id);

        for hosted in [handed_off, descriptor(&replaced)] {
            let served = Inventory {
                terminals: vec![hosted],
                ..Default::default()
            };
            assert_eq!(
                prove(&saved, current.clone(), served, directory.path()),
                Err(CONTINUED.into())
            );
        }
    }

    #[test]
    fn a_finished_descendant_does_not_keep_the_pane() {
        let current = proof("current");
        let directory = tempfile::tempdir().unwrap();
        let saved = session(directory.path(), &other_boot("old"));
        let mut replaced = session(directory.path(), &other_boot("older"));
        replaced.id = TerminalId::new();
        replaced.recovery_origin = Some(saved.id);
        let served = Inventory {
            terminals: vec![descriptor(&replaced)],
            owner_probes: 2,
            ..Default::default()
        };
        assert_eq!(prove(&saved, current, served, directory.path()), Ok(()));
    }

    fn chat(
        id: TerminalId,
        launch: &LaunchRecipe,
        terminal: Option<TerminalSession>,
    ) -> crate::chat::Session {
        crate::chat::Session {
            native_continuity: Default::default(),
            owned_codex_listener: None,
            id,
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Omp,
                recipe: launch.clone(),
                session_id: None,
                draft_model: None,
            },
            proof: None,
            terminal: terminal.map(Box::new),
        }
    }

    #[test]
    fn a_conversation_using_the_terminal_keeps_the_pane_across_a_reboot() {
        let directory = tempfile::tempdir().unwrap();
        let saved = session(directory.path(), &other_boot("old"));
        for chat in [
            chat(saved.id, &saved.launch, None),
            chat(TerminalId::new(), &saved.launch, Some(saved.clone())),
        ] {
            let served = Inventory {
                chats: vec![chat],
                ..Default::default()
            };
            let refusal = prove(&saved, proof("current"), served, directory.path()).unwrap_err();
            assert!(refusal.contains("conversation"), "{refusal}");
        }
    }

    #[test]
    fn only_an_open_agent_using_the_terminal_keeps_the_pane() {
        use crate::agent_execution::{
            Agent, HostedSession, Origin, Placement, Spec, Surface, Target,
        };
        let directory = tempfile::tempdir().unwrap();
        let saved = session(directory.path(), &other_boot("old"));
        let agent = |session, console, closed| Agent {
            name: None,
            id: crate::model::AgentId::new(),
            origin: Origin::User,
            spec: Spec {
                provider: crate::agent::Provider::Claude,
                account: None,
                target: Target {
                    repository: "/execution/.git".into(),
                    directory: "/execution/cwd".into(),
                    placement: None,
                },
                surface: Surface::Chat,
                model: None,
                permission_mode: None,
                reasoning_effort: None,
            },
            placement: Placement::Channel(crate::model::ChannelId::new()),
            session,
            console,
            created_ms: 1,
            closed,
        };
        for open in [
            agent(Some(HostedSession::Terminal(saved.clone())), None, false),
            agent(None, Some(saved.clone()), false),
            agent(
                Some(HostedSession::Chat(chat(saved.id, &saved.launch, None))),
                None,
                false,
            ),
            agent(
                Some(HostedSession::Chat(chat(
                    TerminalId::new(),
                    &saved.launch,
                    Some(saved.clone()),
                ))),
                None,
                false,
            ),
        ] {
            let served = Inventory {
                agents: vec![open],
                // Only the pane that is the agent's conversation asks.
                retained_close: Some(Err(
                    "Cagents couldn't confirm this conversation stopped".into()
                )),
                ..Default::default()
            };
            let refusal = prove(&saved, proof("current"), served, directory.path()).unwrap_err();
            assert!(
                refusal.contains("was kept") || refusal.contains("which Cagents couldn't close"),
                "{refusal}"
            );
        }
        let served = Inventory {
            agents: vec![agent(
                Some(HostedSession::Terminal(saved.clone())),
                None,
                true,
            )],
            owner_probes: 2,
            ..Default::default()
        };
        assert_eq!(
            prove(&saved, proof("current"), served, directory.path()),
            Ok(())
        );
    }

    /// #2102: the pane is an open agent's conversation whose provider the
    /// daemon no longer hosts. Its Close closes that conversation, and its
    /// agent with it, as the conversation's own Close does; the daemon keeps
    /// both when it can't prove nothing of it still runs, and says why.
    #[test]
    fn closing_a_lost_agents_own_pane_closes_its_conversation() {
        use crate::agent_execution::{
            Agent, HostedSession, Origin, Placement, Spec, Surface, Target,
        };
        let directory = tempfile::tempdir().unwrap();
        let saved = session(directory.path(), &proof("old"));
        let agent = |origin| Agent {
            name: None,
            id: crate::model::AgentId::new(),
            origin,
            spec: Spec {
                provider: crate::agent::Provider::Claude,
                account: None,
                target: Target {
                    repository: "/execution/.git".into(),
                    directory: "/execution/cwd".into(),
                    placement: None,
                },
                surface: Surface::Chat,
                model: None,
                permission_mode: None,
                reasoning_effort: None,
            },
            placement: Placement::Channel(crate::model::ChannelId::new()),
            session: Some(HostedSession::Chat(crate::chat::Session {
                native_continuity: crate::chat::NativeContinuity::RetainedClaudeActor {
                    protocol: 2,
                },
                ..chat(saved.id, &saved.launch, None)
            })),
            console: Some(saved.clone()),
            created_ms: 1,
            closed: false,
        };
        let served = Inventory {
            agents: vec![agent(Origin::User)],
            retained_close: Some(Ok(())),
            owner_probes: 2,
            ..Default::default()
        };
        assert_eq!(
            prove(&saved, proof("current"), served, directory.path()),
            Ok(())
        );

        let reason =
            "Cagents couldn't confirm this conversation stopped. Its Cagents helper is gone";
        let served = Inventory {
            agents: vec![agent(Origin::User)],
            retained_close: Some(Err(reason.into())),
            owner_probes: 2,
            ..Default::default()
        };
        let refusal = prove(&saved, proof("current"), served, directory.path()).unwrap_err();
        assert!(
            refusal.contains("which Cagents couldn't close"),
            "{refusal}"
        );
        assert!(refusal.contains(reason), "{refusal}");

        // A scheduled agent is its automation's to end: nothing is asked.
        let served = Inventory {
            agents: vec![agent(Origin::Automation {
                id: uuid::Uuid::new_v4(),
            })],
            ..Default::default()
        };
        let refusal = prove(&saved, proof("current"), served, directory.path()).unwrap_err();
        assert!(refusal.contains("Only what started it"), "{refusal}");

        // A pane kept for another reason keeps its agent too: nothing is
        // closed until every check has let the pane go. The inventory panics
        // on any conversation Close.
        process_with(
            directory.path(),
            format!("CAGENTS_TERMINAL_ID={}", saved.id),
        );
        let served = Inventory {
            agents: vec![agent(Origin::User)],
            owner_probes: 1,
            ..Default::default()
        };
        let refusal = prove(&saved, proof("current"), served, directory.path()).unwrap_err();
        assert!(refusal.contains("4242"), "{refusal}");
    }

    #[test]
    fn the_agent_refusal_names_the_close_command_only_when_it_can_work() {
        use crate::agent_execution::{
            Agent, HostedSession, Origin, Placement, Spec, Surface, Target,
        };
        use crate::chat::NativeContinuity;
        let launch = LaunchRecipe::shell("/execution/cwd".into()).unwrap();
        let chat_with = |continuity| crate::chat::Session {
            native_continuity: continuity,
            ..chat(TerminalId::new(), &launch, None)
        };
        let agent = |session| Agent {
            name: None,
            id: crate::model::AgentId::new(),
            origin: Origin::User,
            spec: Spec {
                provider: crate::agent::Provider::Claude,
                account: None,
                target: Target {
                    repository: "/execution/.git".into(),
                    directory: "/execution/cwd".into(),
                    placement: None,
                },
                surface: Surface::Chat,
                model: None,
                permission_mode: None,
                reasoning_effort: None,
            },
            placement: Placement::Channel(crate::model::ChannelId::new()),
            session,
            console: None,
            created_ms: 1,
            closed: false,
        };
        let boot = proof("current").boot_id;
        // A retained actor that died in this boot closes once the daemon
        // proves nothing of it runs; a conversation with no owner to prove
        // that by has no route.
        assert!(agent_close_can_release(
            &agent(Some(HostedSession::Chat(chat_with(
                NativeContinuity::RetainedClaudeActor { protocol: 2 }
            )))),
            &[],
            &boot
        ));
        let lost = chat_with(NativeContinuity::ReconnectOnly);
        assert!(!agent_close_can_release(
            &agent(Some(HostedSession::Chat(lost.clone()))),
            &[],
            &boot
        ));
        assert!(agent_close_can_release(
            &agent(Some(HostedSession::Chat(lost.clone()))),
            std::slice::from_ref(&lost),
            &boot
        ));
        assert!(!agent_close_can_release(
            &agent(Some(HostedSession::Chat(chat_with(
                NativeContinuity::ReconnectOnly
            )))),
            &[],
            &boot
        ));
        assert!(agent_close_can_release(
            &agent(Some(HostedSession::Chat(chat_with(
                NativeContinuity::Durable {
                    provider_version: "1".into()
                }
            )))),
            &[],
            &boot
        ));
        assert!(agent_close_can_release(&agent(None), &[], &boot));

        let command = |agent: &Agent| format!("cagents agent close {}", agent.id);
        let own = agent(None);
        assert!(open_agent_refusal(&own, &[], &boot).contains(&command(&own)));
        let lost_session = lost.clone();
        let lost_agent = agent(Some(HostedSession::Chat(lost)));
        assert!(!open_agent_refusal(&lost_agent, &[], &boot).contains(&command(&lost_agent)));
        assert!(open_agent_refusal(&lost_agent, &[], &boot).contains("no way to close"));

        // A changed kernel boot gives the daemon a way to close a lost agent.
        let left_behind = crate::chat::Session {
            proof: Some(other_boot("old")),
            ..lost_session.clone()
        };
        let earlier = agent(Some(HostedSession::Chat(left_behind.clone())));
        let named = open_agent_refusal(&earlier, &[], &boot);
        assert!(named.contains(&command(&earlier)), "{named}");
        assert!(named.contains("outside Cagents"), "{named}");
        // Not from this boot's own proof, or from one that isn't complete.
        let this_boot = crate::chat::Session {
            proof: Some(proof("old")),
            ..lost_session.clone()
        };
        let incomplete = crate::chat::Session {
            proof: Some(HostSessionProof {
                host_incarnation: HostIncarnation::new(""),
                ..other_boot("old")
            }),
            ..lost_session
        };
        for session in [this_boot, incomplete] {
            let held = agent(Some(HostedSession::Chat(session)));
            assert!(open_agent_refusal(&held, &[], &boot).contains("no way to close"));
        }
        // Whoever started it decides, and an automation's agent has no route.
        let child = Agent {
            origin: Origin::Child {
                parent: crate::agent_execution::Lineage(TerminalId::new()),
            },
            ..earlier.clone()
        };
        let refusal = open_agent_refusal(&child, &[], &boot);
        assert!(!refusal.contains("cagents agent close"), "{refusal}");
        assert!(refusal.contains("Only what started it"), "{refusal}");
        let scheduled = Agent {
            origin: Origin::Automation {
                id: uuid::Uuid::new_v4(),
            },
            ..earlier
        };
        assert!(open_agent_refusal(&scheduled, &[], &boot).contains("no way to close"));

        // The daemon refuses a shell closing an agent it doesn't own.
        for origin in [
            Origin::Child {
                parent: crate::agent_execution::Lineage(TerminalId::new()),
            },
            Origin::Automation {
                id: uuid::Uuid::new_v4(),
            },
        ] {
            let other = Agent {
                origin,
                ..agent(None)
            };
            let refusal = open_agent_refusal(&other, &[], &boot);
            assert!(!refusal.contains("cagents agent close"), "{refusal}");
            assert!(refusal.contains("Only what started it"), "{refusal}");
        }
    }

    #[test]
    fn an_unreachable_daemon_is_not_proof() {
        let directory = tempfile::tempdir().unwrap();
        let saved = session(directory.path(), &other_boot("old"));
        assert_eq!(
            prove_not_hosted_at(
                &saved,
                &directory.path().join("daemon.sock"),
                directory.path(),
                no_holder,
                &[],
            ),
            Err(UNREACHABLE.into())
        );
    }

    #[test]
    fn a_socket_that_does_not_hold_the_daemon_lease_is_not_proof() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let saved = session(directory.path(), &other_boot("old"));
        // Nothing holds cagentsd.lock, whatever this listener claims to be.
        let server = inventory(&socket, proof("impostor"), Inventory::default());
        assert_eq!(
            prove_not_hosted_at(&saved, &socket, directory.path(), no_holder, &[]),
            Err(UNREACHABLE.into())
        );
        server.join().unwrap();
    }

    #[test]
    fn a_recovery_in_progress_holds_the_proof_back_until_it_has_finished() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let saved = session(directory.path(), &other_boot("old"));
        let _recovering = crate::daemon::RecoveryLease::acquire(&socket, Duration::ZERO).unwrap();
        let refusal = prove_not_hosted_at(&saved, &socket, directory.path(), no_holder, &[])
            .unwrap_err()
            .reason;
        assert!(refusal.contains("being recovered"), "{refusal}");
    }

    #[test]
    fn an_incomplete_saved_identity_is_not_proof() {
        let directory = tempfile::tempdir().unwrap();
        let mut incomplete = other_boot("old");
        incomplete.host_incarnation = HostIncarnation::new("");
        let saved = session(directory.path(), &incomplete);
        let refusal = prove_not_hosted_at(
            &saved,
            &directory.path().join("daemon.sock"),
            directory.path(),
            no_holder,
            &[],
        )
        .unwrap_err()
        .reason;
        assert!(refusal.contains("incomplete"), "{refusal}");
    }
}
