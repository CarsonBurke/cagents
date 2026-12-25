//! Discover a saved terminal’s owner or its approved replay on the host
//! whose recovery lease, holder registry and process table it belongs to.
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
};

use crate::{
    close_proof::{
        NOTHING_STARTED, survivor_refusal, unfinished_check_refusal, unreadable_retry_refusal,
    },
    control::{ControlClient, ControlError},
    daemon::holder_registry::Kind,
    model::{
        HostSessionProof, LaunchRecipe, TerminalContinuity, TerminalId, TerminalSession,
        agent_recovery::{observed_launch_from_hint, reopens_unconfirmed_conversation},
    },
    terminal::ipc::{StartupState, TerminalDescriptor},
    upgrade::{RecoveryKind, ScanError, exact_conversation},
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

fn confirmed_conversation(
    session: &TerminalSession,
) -> Result<Option<(crate::agent::Provider, uuid::Uuid)>, ()> {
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
}

/// Match the work represented by two terminal records within one proven
/// recovery lineage. An agent needs an exact conversation; a plain terminal
/// needs the same launch recipe. Recognition-only evidence can invalidate the
/// launch's conversation, and conflicting exact IDs prevent attachment.
pub fn same_recovery_content(saved: &TerminalSession, hosted: &TerminalSession) -> bool {
    match (
        confirmed_conversation(saved),
        confirmed_conversation(hosted),
    ) {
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

/// Match a hosted terminal against `saved` within a recovery lineage.
///
/// Without a proven predecessor link (`predecessor_linked == false`), this
/// enforces [`same_recovery_content`] strictly. When `predecessor_linked` is
/// `true` and `saved` lacks a confirmed exact conversation UUID, a linked
/// replacement also matches its expected recovery launch — allowing fresh or
/// unconfirmed agent CLIs and shells that later observed a `resume_hint` to
/// reattach after a lost `Spawn` reply.
pub fn matches_recovery_descendant(
    saved: &TerminalSession,
    hosted: &TerminalSession,
    predecessor_linked: bool,
) -> bool {
    if same_recovery_content(saved, hosted) {
        return true;
    }
    if !predecessor_linked
        || saved.owned_codex_listener.is_some()
        || hosted.owned_codex_listener.is_some()
    {
        return false;
    }
    if confirmed_conversation(saved) != Ok(None) {
        return false;
    }
    let reopens_unconfirmed = saved
        .resume_hint
        .as_deref()
        .is_some_and(|hint| reopens_unconfirmed_conversation(hint, &saved.launch));
    if let Ok((planned, kind)) = crate::upgrade::recovery_plan(saved)
        && hosted.launch.starts_the_same(&planned)
        && (kind == RecoveryKind::Picker || saved.resume_hint.is_none())
    {
        return true;
    }
    if reopens_unconfirmed {
        return false;
    }
    let provider_without_opaque_hint = crate::agent::Provider::from_program(&saved.launch.program)
        .is_some()
        && saved
            .resume_hint
            .as_deref()
            .is_none_or(|hint| observed_launch_from_hint(hint).is_some());
    (provider_without_opaque_hint || saved.resume_hint.is_none())
        && hosted.launch.starts_the_same(&saved.launch)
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

struct ForwardLineage<'a> {
    descendants: Vec<&'a TerminalDescriptor>,
    ids: HashSet<TerminalId>,
    has_child: HashSet<TerminalId>,
    has_cycle: bool,
}

/// Walk forward `predecessor` edges starting from `session.id` within
/// `session`'s `recovery_origin`. Never walks backwards along `predecessor`.
fn forward_lineage<'a>(
    session: &TerminalSession,
    terminals: &'a [TerminalDescriptor],
) -> ForwardLineage<'a> {
    let origin = session.recovery_origin.unwrap_or(session.id);
    let mut visited = HashSet::from([session.id]);
    let mut queue = VecDeque::from([session.id]);
    let mut descendants = Vec::new();
    let mut ids = HashSet::new();
    let mut has_child = HashSet::new();
    let mut has_cycle = false;

    while let Some(parent) = queue.pop_front() {
        for terminal in terminals {
            let same_origin = terminal.session.recovery_origin == Some(origin)
                || (terminal.session.id == origin && terminal.session.recovery_origin.is_none());
            if !same_origin || terminal.session.predecessor != Some(parent) {
                continue;
            }
            let child_id = terminal.session.id;
            has_child.insert(parent);
            if session.predecessor == Some(child_id) || !visited.insert(child_id) {
                has_cycle = true;
                continue;
            }
            ids.insert(child_id);
            descendants.push(terminal);
            queue.push_back(child_id);
        }
    }

    ForwardLineage {
        descendants,
        ids,
        has_child,
        has_cycle,
    }
}

fn deterministic_recovery_ids(
    source: TerminalId,
    proof: &HostSessionProof,
    terminals: &[TerminalDescriptor],
) -> HashSet<TerminalId> {
    let mut ids = HashSet::new();
    let mut next = recovery_terminal_id(source, proof);
    while terminals.iter().any(|terminal| terminal.session.id == next) && ids.insert(next) {
        next = recovery_terminal_id(next, proof);
    }
    ids
}

/// The terminal that carries on a saved terminal's work, if a proven lineage
/// names one. An error means a lineage conflict or ambiguity must be preserved.
pub fn adoptable_lineage<'a>(
    session: &TerminalSession,
    expected: &HostSessionProof,
    proof: &HostSessionProof,
    terminals: &'a [TerminalDescriptor],
) -> Result<Option<&'a TerminalDescriptor>, &'static str> {
    // A committed checkpoint or authenticated holder receipt authorizes this
    // exact lineage. Ordinary ID coincidence remains forbidden.
    let mut upgraded_completed = None;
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
            if restored.session.continuity.can_resume_live(proof) {
                return Ok(Some(restored));
            }
            upgraded_completed = Some(restored);
        } else if terminals
            .iter()
            .any(|terminal| terminal.session.id == session.id)
        {
            return Err(
                "a different daemon owns this terminal ID; preserving that session instead of retargeting it",
            );
        }
    }
    // Recovery can span more than one daemon replacement. Upgrade receipts
    // describe only the latest handoff, while the stable recovery origin and
    // forward predecessor chain still identify the saved card's process
    // lineage. Adopt a live descendant when its exact conversation, plain
    // terminal recipe, or predecessor-linked recovery launch agrees.
    let origin = session.recovery_origin.unwrap_or(session.id);
    let forward = forward_lineage(session, terminals);
    if forward.has_cycle {
        return Err("recovery lineage contains a cycle; preserving existing terminals");
    }
    let deterministic = deterministic_recovery_ids(session.id, proof, terminals);
    let mut related = terminals.iter().filter(|terminal| {
        terminal.session.recovery_origin == Some(origin)
            && terminal.session.continuity.can_resume_live(proof)
    });
    let mut descendants = related.clone().filter(|terminal| {
        let linked = forward.ids.contains(&terminal.session.id)
            || (terminal.session.predecessor.is_none()
                && deterministic.contains(&terminal.session.id));
        matches_recovery_descendant(session, &terminal.session, linked)
    });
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
    // No live descendant exists. If a replacement already ran along the
    // forward predecessor chain and exited before the caller learned its
    // identity (for example across a restart after a lost Spawn reply),
    // surface the unique completed leaf instead of authorizing a second run.
    if !forward.descendants.is_empty() {
        let mut leaves = forward
            .descendants
            .iter()
            .copied()
            .filter(|terminal| !forward.has_child.contains(&terminal.session.id));
        let Some(leaf) = leaves.next() else {
            return Err(
                "recovery lineage has no unique terminal leaf; preserving existing terminals",
            );
        };
        if leaves.next().is_some() {
            return Err("multiple recovery descendants claim this saved terminal; preserving them");
        }
        if !matches_recovery_descendant(session, &leaf.session, true) {
            return Err(
                "a recovery descendant shares this lineage but its command or conversation differs; preserving it",
            );
        }
        if matches!(
            leaf.session.continuity,
            TerminalContinuity::RelaunchAvailable { .. } | TerminalContinuity::Exited { .. }
        ) {
            return Ok(Some(leaf));
        }
        return Err("a recovery descendant has uncertain ownership; preserving it");
    }
    Ok(upgraded_completed)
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
    let mut initial_holder_checks = vec![(session.id, original)];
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
        initial_holder_checks.push((replacement_id, Some(candidate)));
        replacement_id = recovery_terminal_id(replacement_id, &proof);
    }
    if conversation_hosted_elsewhere(session, &proof, &terminals) {
        return Err(CONVERSATION_HELD.into());
    }
    // A skipped replacement or recovery-origin sibling may still have a holder,
    // which carries none of the markers the process scan looks for. Only a
    // recorded exit for that exact terminal lets us ignore its output holder.
    // A native provider can outlive its terminal.
    initial_holder_checks.push((replacement_id, None));
    let holder_checks = holder_check_targets(
        session,
        &expected,
        &proof,
        &terminals,
        initial_holder_checks,
    );
    check_holders(&holder_checks, &holder)?;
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

/// Collect every terminal identity whose holder record must be verified before
/// authorizing a replay of `session`.
fn holder_check_targets<'a>(
    session: &TerminalSession,
    expected: &HostSessionProof,
    proof: &HostSessionProof,
    terminals: &'a [TerminalDescriptor],
    initial: Vec<(TerminalId, Option<&'a TerminalDescriptor>)>,
) -> Vec<(TerminalId, Option<&'a TerminalDescriptor>)> {
    let mut checks: Vec<(TerminalId, Option<&'a TerminalDescriptor>)> = Vec::new();
    let mut seen: HashMap<TerminalId, usize> = HashMap::new();
    let mut push = |id: TerminalId, listed: Option<&'a TerminalDescriptor>| {
        if let Some(&index) = seen.get(&id) {
            if checks[index].1.is_none() && listed.is_some() {
                checks[index].1 = listed;
            }
        } else {
            seen.insert(id, checks.len());
            checks.push((id, listed));
        }
    };
    for (id, listed) in initial {
        push(id, listed);
    }
    let origin = session.recovery_origin.unwrap_or(session.id);
    let forward = forward_lineage(session, terminals);
    for terminal in terminals {
        if terminal.session.recovery_origin == Some(origin)
            || terminal.session.id == origin
            || forward.ids.contains(&terminal.session.id)
        {
            push(terminal.session.id, Some(terminal));
        }
    }
    if proof != expected {
        let prior_replacement = recovery_terminal_id(session.id, expected);
        let listed = terminals
            .iter()
            .find(|terminal| terminal.session.id == prior_replacement);
        push(prior_replacement, listed);
    }
    if origin != session.id {
        let listed = terminals
            .iter()
            .find(|terminal| terminal.session.id == origin);
        push(origin, listed);
    }
    if let Some(predecessor) = session.predecessor
        && predecessor != session.id
    {
        let listed = terminals
            .iter()
            .find(|terminal| terminal.session.id == predecessor);
        push(predecessor, listed);
    }
    checks
}

/// Refuse replay if any checked terminal still has a live or unreadable holder
/// record. Only a recorded exit on that exact terminal allows skipping its
/// `Terminal` output holder; a `Native` holder can outlive its terminal.
pub fn check_holders(
    checks: &[(TerminalId, Option<&TerminalDescriptor>)],
    holder: &impl Fn(TerminalId, Kind) -> Result<Option<i32>, String>,
) -> Result<(), String> {
    for &(terminal, listed) in checks {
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
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{
        HostIncarnation, HostSessionId, TerminalExit,
        agent_recovery::{hint_from_launch, observed_hint_from_launch},
    };
    use std::{
        fs::{File, OpenOptions},
        os::{
            fd::AsRawFd,
            unix::{fs::OpenOptionsExt, net::UnixListener},
        },
    };

    struct FakeInventory {
        proof: HostSessionProof,
        terminals: Vec<TerminalDescriptor>,
    }

    impl Inventory for FakeInventory {
        fn host_proof(&self) -> &HostSessionProof {
            &self.proof
        }

        fn for_source(
            &mut self,
            _source: &TerminalSession,
        ) -> Result<Vec<TerminalDescriptor>, String> {
            Ok(self.terminals.clone())
        }

        fn require_ready(&mut self) -> Result<(), String> {
            Ok(())
        }
    }

    fn proof(incarnation: &str) -> HostSessionProof {
        HostSessionProof {
            host_session_id: HostSessionId::new(incarnation),
            boot_id: crate::daemon::read_boot_id().unwrap(),
            host_incarnation: HostIncarnation::new(incarnation),
        }
    }

    fn shell_session(path: &Path, owner: &HostSessionProof) -> TerminalSession {
        TerminalSession {
            id: TerminalId::new(),
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            launch: LaunchRecipe::shell(path.to_owned()).unwrap(),
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::DetachedSameBoot {
                host_session_id: owner.host_session_id.clone(),
                boot_id: owner.boot_id.clone(),
                host_incarnation: owner.host_incarnation.clone(),
            },
        }
    }

    fn descriptor_of(session: TerminalSession) -> TerminalDescriptor {
        let mut descriptor = TerminalDescriptor::relaunchable(
            session.id,
            session.launch.clone(),
            session.transcript_path.clone(),
        );
        descriptor.session = session;
        descriptor
    }

    fn exited_session(mut session: TerminalSession, with_exit: bool) -> TerminalSession {
        session.continuity = TerminalContinuity::RelaunchAvailable {
            recipe: session.launch.clone(),
            last_exit: with_exit.then_some(TerminalExit {
                code: Some(0),
                signal: None,
                occurred_at_unix_ms: 1,
            }),
        };
        session
    }

    fn lease_and_socket(dir: &Path, owner: &HostSessionProof) -> (File, UnixListener, PathBuf) {
        let lock = OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(dir.join("cagentsd.lock"))
            .unwrap();
        assert_eq!(
            unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        serde_json::to_writer(
            &lock,
            &serde_json::json!({
                "pid": std::process::id(),
                "proof": owner,
            }),
        )
        .unwrap();
        let socket = dir.join("daemon.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        (lock, listener, socket)
    }

    #[test]
    fn completed_forward_descendant_across_restart_attaches_without_relaunching() {
        let dir = tempfile::tempdir().unwrap();
        let proc_root = tempfile::tempdir().unwrap();
        let proof_1 = proof("daemon-1");
        let proof_2 = proof("daemon-2");
        let (_lock, _listener, socket) = lease_and_socket(dir.path(), &proof_2);

        let mut saved = shell_session(dir.path(), &proof_1);
        saved.launch.arguments = vec!["-c".into(), "echo once".into()];

        // Daemon 1 spawned R1 under proof_1, then crashed before replying.
        // Daemon 2 adopted R1 after it exited; R1's ID came from proof_1, not
        // recovery_terminal_id(saved.id, &proof_2).
        let r1_id = recovery_terminal_id(saved.id, &proof_1);
        assert_ne!(r1_id, recovery_terminal_id(saved.id, &proof_2));
        let r1 = exited_session(
            replacement_session(&saved, r1_id, saved.launch.clone(), None),
            true,
        );

        for explicit_retry in [false, true] {
            let mut inventory = FakeInventory {
                proof: proof_2.clone(),
                terminals: vec![descriptor_of(r1.clone())],
            };
            let plan = inspect(
                &saved,
                explicit_retry,
                &socket,
                &mut inventory,
                proc_root.path(),
                |_, _| Ok(None),
            )
            .unwrap();
            match plan {
                RecoveryPlan::Attach {
                    session,
                    host,
                    completed,
                } => {
                    assert!(completed, "exited replacement must attach as completed");
                    assert_eq!(session.id, r1_id);
                    assert_eq!(host, proof_2);
                }
                other => panic!(
                    "expected completed Attach for explicit_retry={explicit_retry}, got {other:?}"
                ),
            }
        }

        // Multi-hop chain S -> R1 (exited) -> R2 (exited) attaches the unique
        // latest leaf R2 rather than stale R1.
        let r2_id = TerminalId::new();
        let r2 = exited_session(
            replacement_session(&r1, r2_id, saved.launch.clone(), None),
            true,
        );
        let mut inventory = FakeInventory {
            proof: proof_2.clone(),
            terminals: vec![descriptor_of(r1.clone()), descriptor_of(r2)],
        };
        let plan = inspect(
            &saved,
            true,
            &socket,
            &mut inventory,
            proc_root.path(),
            |_, _| Ok(None),
        )
        .unwrap();
        assert!(matches!(
            plan,
            RecoveryPlan::Attach {
                session,
                completed: true,
                ..
            } if session.id == r2_id
        ));

        // Never walks backwards along `predecessor`: when the saved card is
        // already R1 (live proof on proof_2) and both S and R1 are listed as
        // exited, automatic retry refuses while explicit Retry relaunches R1.
        let mut r1_saved = r1.clone();
        r1_saved.continuity = TerminalContinuity::DetachedSameBoot {
            host_session_id: proof_2.host_session_id.clone(),
            boot_id: proof_2.boot_id.clone(),
            host_incarnation: proof_2.host_incarnation.clone(),
        };
        let s_exited = exited_session(saved, true);
        let terminals = vec![descriptor_of(s_exited), descriptor_of(r1)];

        let mut auto_inv = FakeInventory {
            proof: proof_2.clone(),
            terminals: terminals.clone(),
        };
        assert!(
            inspect(
                &r1_saved,
                false,
                &socket,
                &mut auto_inv,
                proc_root.path(),
                |_, _| Ok(None),
            )
            .is_err()
        );

        let mut explicit_inv = FakeInventory {
            proof: proof_2.clone(),
            terminals,
        };
        let plan = inspect(
            &r1_saved,
            true,
            &socket,
            &mut explicit_inv,
            proc_root.path(),
            |_, _| Ok(None),
        )
        .unwrap();
        assert!(matches!(
            plan,
            RecoveryPlan::Relaunch { id, host, .. }
                if id == recovery_terminal_id(r1_saved.id, &proof_2) && host == proof_2
        ));
    }

    #[test]
    fn forward_descendant_supersedes_completed_upgrade_source_of_original() {
        let dir = tempfile::tempdir().unwrap();
        let proof_1 = proof("daemon-1");
        let proof_2 = proof("daemon-2");
        let saved = shell_session(dir.path(), &proof_1);

        let mut upgraded_original = descriptor_of(exited_session(saved.clone(), true));
        upgraded_original.upgrade_sources = vec![saved.clone()];

        let r1 = exited_session(
            replacement_session(
                &saved,
                recovery_terminal_id(saved.id, &proof_1),
                saved.launch.clone(),
                None,
            ),
            true,
        );
        let r1_id = r1.id;
        let terminals = vec![upgraded_original, descriptor_of(r1)];
        let matched = adoptable_lineage(&saved, &proof_1, &proof_2, &terminals)
            .unwrap()
            .expect("completed forward descendant should supersede stale original");
        assert_eq!(matched.session.id, r1_id);
    }

    #[test]
    fn forward_lineage_fails_closed_on_cycles_ambiguity_and_mismatches() {
        let dir = tempfile::tempdir().unwrap();
        let proof_1 = proof("daemon-1");
        let proof_2 = proof("daemon-2");
        let saved = shell_session(dir.path(), &proof_1);

        // Cycle 1: corrupted root S -> R1 -> S (with upgrade_sources so the
        // different-daemon ID check passes and forward_lineage detects the cycle).
        let r1 = exited_session(
            replacement_session(&saved, TerminalId::new(), saved.launch.clone(), None),
            true,
        );
        let mut cyclic_root = exited_session(saved.clone(), true);
        cyclic_root.predecessor = Some(r1.id);
        let mut cyclic_root_desc = descriptor_of(cyclic_root);
        cyclic_root_desc.upgrade_sources = vec![saved.clone()];
        let cycle_terminals = vec![cyclic_root_desc, descriptor_of(r1.clone())];
        let cycle_err = adoptable_lineage(&saved, &proof_1, &proof_2, &cycle_terminals)
            .err()
            .expect("root cycle must fail closed");
        assert!(cycle_err.contains("cycle"), "{cycle_err}");

        // Cycle 2: non-root cycle S -> R1 -> R2 -> R1.
        let r2_cycle = exited_session(
            replacement_session(&r1, TerminalId::new(), saved.launch.clone(), None),
            true,
        );
        let mut r1_back_edge = r1.clone();
        r1_back_edge.predecessor = Some(r2_cycle.id);
        let non_root_cycle = vec![
            descriptor_of(r1.clone()),
            descriptor_of(r2_cycle),
            descriptor_of(r1_back_edge),
        ];
        let non_root_err = adoptable_lineage(&saved, &proof_1, &proof_2, &non_root_cycle)
            .err()
            .expect("non-root cycle must fail closed");
        assert!(non_root_err.contains("cycle"), "{non_root_err}");

        // Cycle 3: corrupted 2-cycle when `saved` itself is absent from
        // `terminals` (`saved.predecessor == Some(r1.id)` and `r1.predecessor == Some(saved.id)`).
        let mut two_cycle_saved = saved.clone();
        two_cycle_saved.predecessor = Some(r1.id);
        let two_cycle_err = adoptable_lineage(
            &two_cycle_saved,
            &proof_1,
            &proof_2,
            &[descriptor_of(r1.clone())],
        )
        .err()
        .expect("two-cycle with absent saved terminal must fail closed");
        assert!(two_cycle_err.contains("cycle"), "{two_cycle_err}");

        // Branching ambiguity: S -> R1 and S -> R2 (two exited leaves).
        let r2 = exited_session(
            replacement_session(&saved, TerminalId::new(), saved.launch.clone(), None),
            true,
        );
        let branch_terminals = vec![descriptor_of(r1.clone()), descriptor_of(r2)];
        let branch_err = adoptable_lineage(&saved, &proof_1, &proof_2, &branch_terminals)
            .err()
            .expect("conflicting branches must fail closed");
        assert!(
            branch_err.contains("multiple recovery descendants"),
            "{branch_err}"
        );

        // Mismatched launch on unique exited leaf.
        let mut mismatched = r1.clone();
        mismatched.launch.arguments.push("--other".into());
        let mismatch_err =
            adoptable_lineage(&saved, &proof_1, &proof_2, &[descriptor_of(mismatched)])
                .err()
                .expect("mismatched descendant must fail closed");
        assert!(
            mismatch_err.contains("command or conversation differs"),
            "{mismatch_err}"
        );

        // Foreign live proof on unique leaf (uncertain ownership).
        let mut foreign = r1;
        let proof_3 = proof("daemon-3");
        foreign.continuity = TerminalContinuity::DetachedSameBoot {
            host_session_id: proof_3.host_session_id,
            boot_id: proof_3.boot_id,
            host_incarnation: proof_3.host_incarnation,
        };
        let foreign_err = adoptable_lineage(&saved, &proof_1, &proof_2, &[descriptor_of(foreign)])
            .err()
            .expect("foreign live proof must fail closed");
        assert!(foreign_err.contains("uncertain ownership"), "{foreign_err}");
    }

    #[test]
    fn holder_checks_cover_recovery_origin_siblings_and_prior_proof_candidate() {
        let dir = tempfile::tempdir().unwrap();
        let proc_root = tempfile::tempdir().unwrap();
        let proof_1 = proof("daemon-1");
        let proof_2 = proof("daemon-2");
        let (_lock, _listener, socket) = lease_and_socket(dir.path(), &proof_2);

        // Unlisted replacement created under proof_1 whose holder is still live.
        let saved = shell_session(dir.path(), &proof_1);
        let prior_id = recovery_terminal_id(saved.id, &proof_1);
        let mut inv = FakeInventory {
            proof: proof_2.clone(),
            terminals: Vec::new(),
        };
        let err = inspect(
            &saved,
            true,
            &socket,
            &mut inv,
            proc_root.path(),
            |terminal, kind| Ok((terminal == prior_id && kind == Kind::Terminal).then_some(4242)),
        )
        .err()
        .expect("live holder for prior-proof replacement must block relaunch");
        assert!(err.contains("PID 4242"), "{err}");

        // Recovery-origin sibling R1 listed while R2 retries: an unconfirmed
        // exit blocks on Terminal holder, a recorded exit still blocks on
        // Native holder, and a recorded exit allows Terminal output holder.
        let origin = saved.id;
        let mut r1 = replacement_session(&saved, TerminalId::new(), saved.launch.clone(), None);
        let mut r2 = replacement_session(&r1, TerminalId::new(), saved.launch, None);
        r2.continuity = TerminalContinuity::DetachedSameBoot {
            host_session_id: proof_1.host_session_id,
            boot_id: proof_1.boot_id,
            host_incarnation: proof_1.host_incarnation,
        };
        assert_eq!(r1.recovery_origin, Some(origin));
        assert_eq!(r2.recovery_origin, Some(origin));

        for (r1_has_exit, kind, should_block) in [
            (false, Kind::Terminal, true),
            (true, Kind::Native, true),
            (true, Kind::Terminal, false),
        ] {
            r1 = exited_session(r1, r1_has_exit);
            let mut inv = FakeInventory {
                proof: proof_2.clone(),
                terminals: vec![descriptor_of(r1.clone())],
            };
            let result = inspect(
                &r2,
                true,
                &socket,
                &mut inv,
                proc_root.path(),
                |terminal, holder_kind| {
                    Ok((terminal == r1.id && holder_kind == kind).then_some(5151))
                },
            );
            if should_block {
                let reason = result.err().expect("sibling holder must block relaunch");
                assert!(reason.contains("PID 5151"), "{reason}");
            } else {
                assert!(matches!(result, Ok(RecoveryPlan::Relaunch { .. })));
            }
        }
    }

    #[test]
    fn matches_recovery_descendant_allows_linked_fresh_agent_and_hinted_shell_only() {
        let dir = tempfile::tempdir().unwrap();
        let proc_root = tempfile::tempdir().unwrap();
        let proof_1 = proof("daemon-1");
        let proof_2 = proof("daemon-2");
        let (_lock, _listener, socket) = lease_and_socket(dir.path(), &proof_2);

        let uuid_a = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        let uuid_b = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";

        // 1. Fresh unconfirmed agent CLI (no exact conversation UUID).
        let mut fresh_saved = shell_session(dir.path(), &proof_1);
        fresh_saved.launch.program = "claude".into();
        let mut fresh_hosted = shell_session(dir.path(), &proof_2);
        fresh_hosted.recovery_origin = Some(fresh_saved.id);
        fresh_hosted.predecessor = Some(fresh_saved.id);
        fresh_hosted.launch = fresh_saved.launch.clone();

        // Strict helper still rejects generic providers.
        assert!(!same_recovery_content(&fresh_saved, &fresh_hosted));
        // Unlinked is still rejected.
        assert!(!matches_recovery_descendant(
            &fresh_saved,
            &fresh_hosted,
            false
        ));
        // Predecessor-linked matches both direct launch and recovery picker,
        // even after the replacement observes a resume hint.
        assert!(matches_recovery_descendant(
            &fresh_saved,
            &fresh_hosted,
            true
        ));
        let mut observed_exact = fresh_saved.launch.clone();
        observed_exact.arguments = vec!["--resume".into(), uuid_a.into()];
        let exact_hint = hint_from_launch(&observed_exact).unwrap();
        let mut hosted_with_hint = fresh_hosted.clone();
        hosted_with_hint.resume_hint = Some(exact_hint.clone());
        assert!(matches_recovery_descendant(
            &fresh_saved,
            &hosted_with_hint,
            true
        ));
        assert!(!matches_recovery_descendant(
            &fresh_saved,
            &hosted_with_hint,
            false
        ));

        let mut picker_hosted = fresh_hosted.clone();
        picker_hosted.launch.arguments = vec!["--resume".into()];
        assert!(matches_recovery_descendant(
            &fresh_saved,
            &picker_hosted,
            true
        ));
        assert!(!matches_recovery_descendant(
            &fresh_saved,
            &picker_hosted,
            false
        ));

        // Mismatched provider, arguments, cwd, env, direct UUID launch, or
        // owned Codex listener are all rejected even when predecessor-linked.
        let mut wrong_provider = fresh_hosted.clone();
        wrong_provider.launch.program = "codex".into();
        assert!(!matches_recovery_descendant(
            &fresh_saved,
            &wrong_provider,
            true
        ));

        let mut wrong_cwd = fresh_hosted.clone();
        wrong_cwd.launch.working_directory = dir.path().join("other");
        assert!(!matches_recovery_descendant(&fresh_saved, &wrong_cwd, true));

        let mut wrong_env = fresh_hosted.clone();
        wrong_env
            .launch
            .environment
            .insert("CLAUDE_CONFIG_DIR".into(), "/other".into());
        assert!(!matches_recovery_descendant(&fresh_saved, &wrong_env, true));

        let mut wrong_args = fresh_hosted.clone();
        wrong_args.launch.arguments = vec!["--resume".into(), uuid_a.into()];
        assert!(!matches_recovery_descendant(
            &fresh_saved,
            &wrong_args,
            true
        ));

        let mut owned_listener = fresh_hosted.clone();
        owned_listener.owned_codex_listener = Some(crate::chat::OwnedCodexListener {
            socket: dir.path().join("codex.sock"),
            allocator: proof_2.clone(),
        });
        assert!(!matches_recovery_descendant(
            &fresh_saved,
            &owned_listener,
            true
        ));
        let mut saved_owned_listener = fresh_saved.clone();
        saved_owned_listener.owned_codex_listener = owned_listener.owned_codex_listener;
        assert!(!matches_recovery_descendant(
            &saved_owned_listener,
            &fresh_hosted,
            true
        ));

        // 2. Shell without resume_hint whose linked replacement gained one.
        let shell_saved = shell_session(dir.path(), &proof_1);
        let mut shell_hosted = shell_session(dir.path(), &proof_2);
        shell_hosted.recovery_origin = Some(shell_saved.id);
        shell_hosted.predecessor = Some(shell_saved.id);
        shell_hosted.resume_hint = Some(exact_hint);
        assert!(!same_recovery_content(&shell_saved, &shell_hosted));
        assert!(!matches_recovery_descendant(
            &shell_saved,
            &shell_hosted,
            false
        ));
        assert!(matches_recovery_descendant(
            &shell_saved,
            &shell_hosted,
            true
        ));
        let mut shell_wrong_cmd = shell_hosted.clone();
        shell_wrong_cmd.launch.arguments.push("-l".into());
        assert!(!matches_recovery_descendant(
            &shell_saved,
            &shell_wrong_cmd,
            true
        ));

        // 3. Already-UUID-confirmed terminal rejects mismatched or unconfirmed
        // replacements even when predecessor-linked.
        let mut confirmed_saved = fresh_saved.clone();
        confirmed_saved.launch.arguments = vec!["--resume".into(), uuid_a.into()];
        let mut other_uuid = fresh_hosted;
        other_uuid.launch.arguments = vec!["--resume".into(), uuid_b.into()];
        assert!(!matches_recovery_descendant(
            &confirmed_saved,
            &other_uuid,
            true
        ));
        assert!(!matches_recovery_descendant(
            &confirmed_saved,
            &picker_hosted,
            true
        ));
        let recognized_hint = observed_hint_from_launch(&fresh_saved.launch).unwrap();
        let mut cleared_hosted = confirmed_saved.clone();
        cleared_hosted.id = TerminalId::new();
        cleared_hosted.recovery_origin = Some(confirmed_saved.id);
        cleared_hosted.predecessor = Some(confirmed_saved.id);
        cleared_hosted.resume_hint = Some(recognized_hint.clone());
        assert!(!matches_recovery_descendant(
            &confirmed_saved,
            &cleared_hosted,
            true
        ));

        // Recognition-only hint on saved rejects stale UUID replay even when
        // linked, while accepting the authorized picker launch when linked.
        let mut cleared_saved = confirmed_saved.clone();
        cleared_saved.resume_hint = Some(recognized_hint);
        let mut stale_replay = confirmed_saved;
        stale_replay.id = TerminalId::new();
        stale_replay.recovery_origin = Some(cleared_saved.id);
        stale_replay.predecessor = Some(cleared_saved.id);
        assert!(!matches_recovery_descendant(
            &cleared_saved,
            &stale_replay,
            true
        ));
        assert!(matches_recovery_descendant(
            &cleared_saved,
            &picker_hosted,
            true
        ));
        assert!(!matches_recovery_descendant(
            &cleared_saved,
            &picker_hosted,
            false
        ));

        // 4. End-to-end inspect adopts linked live fresh agent and hinted shell
        // both across restart and on the same daemon, while refusing unlinked.
        let mut same_daemon_saved = fresh_saved.clone();
        same_daemon_saved.continuity = TerminalContinuity::DetachedSameBoot {
            host_session_id: proof_2.host_session_id.clone(),
            boot_id: proof_2.boot_id.clone(),
            host_incarnation: proof_2.host_incarnation.clone(),
        };
        for candidate_saved in [&fresh_saved, &same_daemon_saved] {
            let mut inv = FakeInventory {
                proof: proof_2.clone(),
                terminals: vec![descriptor_of(picker_hosted.clone())],
            };
            let plan = inspect(
                candidate_saved,
                true,
                &socket,
                &mut inv,
                proc_root.path(),
                |_, _| Ok(None),
            )
            .unwrap();
            assert!(matches!(
                plan,
                RecoveryPlan::Attach {
                    session,
                    completed: false,
                    ..
                } if session.id == picker_hosted.id
            ));
        }

        let shell_hosted_id = shell_hosted.id;
        let mut shell_inv = FakeInventory {
            proof: proof_2.clone(),
            terminals: vec![descriptor_of(shell_hosted)],
        };
        let plan = inspect(
            &shell_saved,
            false,
            &socket,
            &mut shell_inv,
            proc_root.path(),
            |_, _| Ok(None),
        )
        .unwrap();
        assert!(matches!(
            plan,
            RecoveryPlan::Attach {
                session,
                completed: false,
                ..
            } if session.id == shell_hosted_id
        ));

        // Deterministic recovery ID fallback accepts `predecessor: None`, but
        // rejects a contradictory `predecessor: Some(other)`.
        let mut deterministic_hosted = picker_hosted.clone();
        deterministic_hosted.id = recovery_terminal_id(fresh_saved.id, &proof_2);
        deterministic_hosted.predecessor = None;
        let det_match = adoptable_lineage(
            &fresh_saved,
            &proof_1,
            &proof_2,
            &[descriptor_of(deterministic_hosted.clone())],
        )
        .unwrap()
        .expect("deterministic ID without predecessor should adopt");
        assert_eq!(det_match.session.id, deterministic_hosted.id);

        deterministic_hosted.predecessor = Some(TerminalId::new());
        let det_err = adoptable_lineage(
            &fresh_saved,
            &proof_1,
            &proof_2,
            &[descriptor_of(deterministic_hosted)],
        )
        .err()
        .expect("contradictory predecessor must not use deterministic ID fallback");
        assert!(
            det_err.contains("command or conversation differs"),
            "{det_err}"
        );

        let mut unlinked = picker_hosted;
        unlinked.predecessor = None;
        let mut unlinked_inv = FakeInventory {
            proof: proof_2,
            terminals: vec![descriptor_of(unlinked)],
        };
        let refused = inspect(
            &fresh_saved,
            true,
            &socket,
            &mut unlinked_inv,
            proc_root.path(),
            |_, _| Ok(None),
        )
        .err()
        .expect("unlinked fresh agent must still be refused");
        assert!(
            refused.contains("command or conversation differs"),
            "{refused}"
        );
    }
}
