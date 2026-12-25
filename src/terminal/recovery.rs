//! Discover a saved terminal’s owner or its approved replay on the host
//! whose recovery lease, holder registry and process table it belongs to.
use std::path::{Path, PathBuf};

use crate::{
    close_proof::{
        NOTHING_STARTED, survivor_refusal, unfinished_check_refusal, unreadable_retry_refusal,
    },
    control::{ControlClient, ControlError},
    model::{
        HostSessionProof, LaunchRecipe, TerminalContinuity, TerminalId, TerminalSession,
        agent_recovery::reopens_unconfirmed_conversation,
    },
    terminal::ipc::{StartupState, TerminalDescriptor},
    upgrade::{ScanError, exact_conversation},
};

/// What discovery proved under the daemon’s recovery lease. The caller must
/// hold that lease until it has attached or the admitted replay has settled.
#[derive(Debug)]
pub enum RecoveryPlan {
    Attach {
        session: Box<TerminalSession>,
        host: HostSessionProof,
        completed: bool,
    },
    Relaunch {
        id: TerminalId,
        recipe: LaunchRecipe,
        host: HostSessionProof,
    },
    /// A verified same-boot holder cleanup receipt proves the saved terminal
    /// was already released, so automatic recovery must not relaunch it.
    AlreadyClosed { host: HostSessionProof },
}

/// The daemon cannot prove absence until its retained terminals are known.
pub const TERMINALS_RESTORING: &str = "the daemon is still restoring terminals after its restart";
pub const TERMINAL_ALREADY_CLOSED: &str =
    "the terminal already closed; use Retry to launch it again";
pub const RETRY_UNAVAILABLE: &str = "cagents can't restart this agent. Its saved command may reopen a conversation the agent has since left, and cagents can't open the agent's conversation picker instead. Open a new terminal to keep working.";

/// Match the work represented by two terminal records within one proven
/// recovery lineage. An agent needs an exact conversation; a plain terminal
/// needs the same launch recipe. Recognition-only evidence can invalidate the
/// launch's conversation, and conflicting exact IDs prevent attachment.
pub fn same_recovery_content(saved: &TerminalSession, hosted: &TerminalSession) -> bool {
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

const CONVERSATION_HELD: &str = "the saved agent conversation is already hosted by another terminal; preserving the live session";

pub fn refuse_conversation_held_elsewhere(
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

/// Whether the daemon admits ordinary requests, so that an inventory it gives
/// now can show a terminal is gone. It answers this even while it restores,
/// so a pane can say why it is waiting rather than relay the refusal.
pub fn admitted(state: StartupState) -> Result<(), String> {
    match state {
        StartupState::Ready => Ok(()),
        StartupState::Restoring { .. } => Err(TERMINALS_RESTORING.into()),
        StartupState::Retained { detail } => Err(format!(
            "Startup recovery retained original ownership: {detail}"
        )),
    }
}

/// [`admitted`], asked of a connected daemon.
pub fn ensure_admitted(client: &mut ControlClient) -> Result<(), String> {
    admitted(client.startup_state().map_err(|error| error.to_string())?)
}

/// Has a ready daemon reconnect `source` if it is the console of an agent it
/// holds, so that listing again shows it. Nothing else is started. A terminal
/// that exited but is still listed is attached and detached: it can be such a
/// console too, and launching another beside it would give the agent two.
pub fn reconnect_held(client: &mut ControlClient, source: &TerminalSession) -> Result<(), String> {
    client
        .reconnect_held_console(source.id)
        .map_err(|error| match error {
            // The daemon's own words say how to end the hold.
            ControlError::Remote { message, .. } => message,
            error => error.to_string(),
        })
}

pub fn list_terminals_for_source(
    client: &mut ControlClient,
    source: &TerminalSession,
) -> Result<Vec<TerminalDescriptor>, String> {
    client
        .list_for_terminal_sources([source])
        .map_err(|error| error.to_string())
}

/// The live terminal that carries on a saved terminal's work, if a proven
/// lineage names one. An error means a live terminal has a conflicting claim
/// that recovery must preserve.
pub fn adoptable_lineage<'a>(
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
pub fn conversation_hosted_elsewhere(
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

/// The original session, still live under the same authenticated daemon.
pub fn live_on_original_host<'a>(
    session: &TerminalSession,
    proof: &HostSessionProof,
    terminals: &'a [TerminalDescriptor],
) -> Option<&'a TerminalDescriptor> {
    if !session.continuity.can_resume_live(proof) {
        return None;
    }
    terminals.iter().find(|terminal| {
        terminal.session.id == session.id
            && terminal.session.launch == session.launch
            && terminal.session.continuity.can_resume_live(proof)
    })
}

/// What Retry reaches in this inventory. A lineage conflict is an answer too:
/// a terminal the daemon lists already holds this work.
fn reached<'a>(
    session: &TerminalSession,
    expected: &HostSessionProof,
    proof: &HostSessionProof,
    terminals: &'a [TerminalDescriptor],
) -> Result<Option<Reached<'a>>, String> {
    if let Some(terminal) = live_on_original_host(session, proof, terminals) {
        return Ok(Some(Reached::Live(terminal)));
    }
    Ok(adoptable_lineage(session, expected, proof, terminals)?.map(Reached::Lineage))
}

#[doc(hidden)]
pub fn recovery_terminal_id(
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

/// Validate saved ownership before taking a recovery lease.
pub fn require_live_proof(session: &TerminalSession) -> Result<HostSessionProof, &'static str> {
    let expected = session
        .continuity
        .live_proof()
        .ok_or("terminal has no live proof")?;
    if !expected.is_complete() {
        return Err("terminal ownership proof is incomplete; automatic recovery is unsafe");
    }
    Ok(expected)
}

/// The daemon inventory used to prove a terminal's current ownership.
pub trait Inventory {
    fn host_proof(&self) -> &HostSessionProof;
    fn for_source(&mut self, source: &TerminalSession) -> Result<Vec<TerminalDescriptor>, String>;
    fn require_ready(&mut self) -> Result<(), String>;
    /// Reconnects `source` if it is the console of an agent the daemon holds,
    /// so that the next read shows it. Only a person's press asks for that; a
    /// read-only pass leaves it held.
    fn reconnect(&mut self, _source: &TerminalSession) -> Result<(), String> {
        Ok(())
    }
}

impl Inventory for ControlClient {
    fn host_proof(&self) -> &HostSessionProof {
        self.proof()
    }

    fn for_source(&mut self, source: &TerminalSession) -> Result<Vec<TerminalDescriptor>, String> {
        list_terminals_for_source(self, source)
    }

    fn require_ready(&mut self) -> Result<(), String> {
        ensure_admitted(self)
    }

    fn reconnect(&mut self, source: &TerminalSession) -> Result<(), String> {
        reconnect_held(self, source)
    }
}

/// Read and verify the terminal on this host. The caller already holds its
/// recovery lease, and decides when it can use the resulting plan.
pub fn inspect(
    session: &TerminalSession,
    explicit_retry: bool,
    socket: &Path,
    inventory: &mut impl Inventory,
    proc_root: &Path,
    holder: impl Fn(TerminalId, crate::daemon::holder_registry::Kind) -> Result<Option<i32>, String>,
) -> Result<RecoveryPlan, String> {
    let expected = require_live_proof(session)?;
    let proof = inventory.host_proof().clone();
    let mut terminals = inventory.for_source(session)?;
    // A daemon still restoring lists and attaches, so a terminal it lists is
    // reached as before. One it doesn't list may be among those still being
    // restored, and the replacement a press would go on to ask for is refused
    // until then, so the press says that, and reads the inventory again once
    // the daemon is ready. Nor is the console of a held agent listed until it
    // reconnects, which the press asks for.
    if explicit_retry && reached(session, &expected, &proof, &terminals)?.is_none() {
        inventory.require_ready()?;
        inventory.reconnect(session)?;
        terminals = inventory.for_source(session)?;
    }
    match reached(session, &expected, &proof, &terminals)? {
        Some(Reached::Live(terminal)) => {
            return Ok(RecoveryPlan::Attach {
                completed: false,
                session: Box::new(terminal.session.clone()),
                host: expected,
            });
        }
        Some(Reached::Lineage(restored)) => {
            crate::daemon::replacement_owner(socket, &proof)
                .map_err(|error| format!("cannot establish upgraded daemon ownership: {error}"))?;
            return Ok(RecoveryPlan::Attach {
                completed: !restored.session.continuity.can_resume_live(&proof),
                session: Box::new(restored.session.clone()),
                host: proof,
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
    let plan = crate::upgrade::recovery_plan(session);
    let planned_recipe = plan
        .as_ref()
        .map_or_else(|_| session.launch.clone(), |(recipe, _)| recipe.clone());
    // A lost Spawn reply is not evidence that Spawn failed. Use one stable
    // candidate per source/daemon and discover it before authorizing a replay.
    let mut replacement_id = recovery_terminal_id(session.id, &proof);
    let mut holder_checks = vec![(session.id, original)];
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
            return Ok(RecoveryPlan::Attach {
                completed: false,
                session: Box::new(candidate.session.clone()),
                host: proof,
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
        holder_checks.push((replacement_id, Some(candidate)));
        replacement_id = recovery_terminal_id(replacement_id, &proof);
    }
    if conversation_hosted_elsewhere(session, &proof, &terminals) {
        return Err(CONVERSATION_HELD.into());
    }
    // A skipped replacement may still have a holder, which carries none of the
    // markers the process scan looks for. Only a recorded exit for that exact
    // terminal lets us ignore its output holder. A native provider can outlive
    // its terminal.
    use crate::daemon::holder_registry::Kind;
    holder_checks.push((replacement_id, None));
    for (terminal, listed) in holder_checks {
        let exited = listed.is_some_and(|listed| {
            matches!(
                listed.session.continuity,
                TerminalContinuity::RelaunchAvailable {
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
                    "This terminal's earlier process (PID {pid}) may still be running, {NOTHING_STARTED}: a second copy could run beside it. If you no longer need what it was running, stop that process, then use Retry or Close again. Otherwise leave this pane open."
                ));
            }
        }
    }
    if !explicit_retry
        && expected.boot_id == proof.boot_id
        && match crate::terminal::holder::cleanup::has_verified_closed_receipt_for_socket(
            socket,
            session,
            &proof.boot_id,
            false,
        ) {
            Ok(verified) => verified,
            Err(error) => {
                tracing::warn!(
                    %error,
                    terminal = %session.id,
                    "could not verify terminal cleanup receipt for recovery"
                );
                false
            }
        }
    {
        if crate::daemon::replacement_owner(socket, &proof)
            .map_err(|error| format!("daemon ownership changed during recovery: {error}"))?
            != owner
        {
            return Err("daemon ownership changed during recovery".into());
        }
        return Ok(RecoveryPlan::AlreadyClosed { host: proof });
    }
    if let Some(survivor) = crate::upgrade::surviving_process(session, owner, proc_root, &[])
        .map_err(|error| {
            tracing::warn!(%error, terminal = %session.id, "could not finish the process check for Retry");
            match error {
                ScanError::Unreadable(_) => unreadable_retry_refusal(),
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
        Err(_) if explicit_retry => {
            if session
                .resume_hint
                .as_deref()
                .is_some_and(|hint| reopens_unconfirmed_conversation(hint, &session.launch))
            {
                return Err(RETRY_UNAVAILABLE.into());
            }
            (session.launch.clone(), "explicit replay")
        }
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
    Ok(RecoveryPlan::Relaunch {
        id: replacement_id,
        recipe,
        host: proof,
    })
}

/// Build a new session from the authorized replay, keeping the original's
/// lineage but carrying none of its retired worker's custody.
pub fn replacement_session(
    source: &TerminalSession,
    id: TerminalId,
    recipe: LaunchRecipe,
    transcript_path: Option<PathBuf>,
) -> TerminalSession {
    TerminalSession {
        id,
        owned_codex_listener: None,
        recovery_origin: Some(source.recovery_origin.unwrap_or(source.id)),
        predecessor: Some(source.id),
        launch: recipe.clone(),
        transcript_path,
        resume_hint: source
            .agent_resume_recipe()
            .and_then(|_| source.resume_hint.clone()),
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe,
            last_exit: None,
        },
    }
}
