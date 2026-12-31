//! Startup loss reconciliation, ended-actor collection, and retired receipt compaction.

use super::*;

/// Name passed to `InputPayload::Once` for a retained-helper run submission.
pub(in crate::host) fn run_claim_name(run: crate::model::RunId, claim_id: uuid::Uuid) -> String {
    format!("run:{run}:{claim_id}")
}

fn is_healthy_adopted_chat(handle: &Handle) -> bool {
    !handle.is_close_only()
        && !handle.is_read_only_history()
        && handle.owns_work()
        && !handle.is_completed()
        && !handle.lost_helper()
        && !handle.is_out_of_reach()
        && handle.failure().is_none()
        && handle.continuity_loss().is_none()
}

/// These IDs came from the authenticated actor's journal at attachment, not
/// from a user pane, busy bit, or a prior daemon's accepted dispatch record.
/// Each run is paired with the attachment's resident source, its confirmed
/// projection, and the descriptor its agent is bound to when that names the
/// same process. `persist_identity` rebinds the agent to the projection of the
/// conversation an outcome followed before the census row and the outcome
/// commit; a failure or restart in between leaves the agent on that projection,
/// and its runs stay protected for the helper's outcome. Every adopted helper's
/// descriptors are listed too, whether or not it owns a run, so a conversation
/// whose helper is missing from them is one this daemon did not adopt.
///
/// A chat whose helper didn't answer the start keeps what it was doing until
/// the helper does, or has ended.
///
/// An agent held because its console could not reconnect keeps its runs too:
/// its helper was authenticated and still owns them. It is not listed as an
/// adopted one, since a prompt it never reported starting may be with it.
pub(in crate::host) fn retained_runs(host: &SharedHost) -> crate::host::model::Retained {
    let floor = crate::upgrade::floor::load();
    let prepared_upgrade = match crate::upgrade::handoff::Store::existing() {
        Ok(Some(store)) => match store.load() {
            Ok(Some(checkpoint)) => checkpoint.phase == crate::upgrade::handoff::Phase::Prepared,
            Ok(None) => false,
            Err(_) => true,
        },
        Ok(None) => false,
        Err(_) => true,
    };
    let boot_id = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .proof()
        .boot_id
        .clone();
    let (disk_occupied, holder_scan_ok) = scan_holder_directories(&boot_id);
    let (actors, adopted_candidates, current_proof, startup_blocked, mut occupied_sessions) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let proof = state.proof().clone();
        let startup_blocked = state.startup_recovery().is_some();
        let mut occupied = BTreeSet::new();
        occupied.extend(state.chats.keys().copied());
        occupied.extend(state.terminals.keys().copied());
        occupied.extend(state.native_actor_startups.keys().copied());
        occupied.extend(state.chat_spawning.all().map(|session| session.id));
        let actors = state
            .chats
            .values()
            .filter_map(|record| {
                let identity = record.handle().actor_identity()?;
                (identity.instance == record.execution_instance())
                    .then(|| (record.handle(), record.session()))
            })
            .collect::<Vec<_>>();
        let adopted_candidates = match &floor {
            Ok(ledger) => state
                .chats
                .iter()
                .filter_map(|(&id, record)| {
                    #[cfg(target_os = "linux")]
                    let deferred = state.workspace_deferred_native.contains_key(&id);
                    #[cfg(not(target_os = "linux"))]
                    let deferred = false;
                    if deferred || state.held_agent(id).is_some() || ledger.blocks_id(id) {
                        return None;
                    }
                    let handle = record.handle();
                    if handle
                        .actor_identity()
                        .is_some_and(|identity| identity.instance != record.execution_instance())
                    {
                        return None;
                    }
                    let session = record.session();
                    (session.proof.as_ref() == Some(&proof)).then_some((handle, session))
                })
                .collect::<Vec<_>>(),
            Err(_) => Vec::new(),
        };
        (actors, adopted_candidates, proof, startup_blocked, occupied)
    };
    occupied_sessions.extend(disk_occupied);
    let returning = returning_chats(host);
    occupied_sessions.extend(&returning);
    let registry = crate::host::agent_execution::registry(host).ok();
    let current_proof = current_proof.is_complete().then_some(current_proof);
    let allow_claim_recovery =
        floor.is_ok() && !prepared_upgrade && !startup_blocked && current_proof.is_some();
    let abandoned_pending_actors = match (
        allow_claim_recovery,
        current_proof.as_ref(),
        registry.as_ref(),
    ) {
        (true, Some(proof), Some(registry)) => {
            abandoned_pending_launch_actors(proof, registry, &occupied_sessions)
        }
        _ => BTreeSet::new(),
    };
    let mut retained = crate::host::model::Retained {
        runs: Vec::new(),
        actors: Vec::new(),
        returning,
        current_proof,
        allow_claim_recovery,
        adopted_chats: Vec::new(),
        occupied_sessions,
        holder_scan_ok,
        abandoned_pending_actors,
        sending_verdicts: BTreeMap::new(),
    };
    let pending_sends = if allow_claim_recovery
        && let Some(proof) = retained.current_proof.as_ref()
        && let Some(registry) = registry.as_ref()
    {
        registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .pending_retained_sends(proof)
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "cannot read pending retained send claims");
                Vec::new()
            })
    } else {
        Vec::new()
    };
    let mut protected_runs: BTreeMap<TerminalId, BTreeSet<crate::model::RunId>> = BTreeMap::new();
    if !pending_sends.is_empty() {
        let mut by_actor: BTreeMap<
            (TerminalId, uuid::Uuid),
            Vec<crate::host::model::PendingRetainedSend>,
        > = BTreeMap::new();
        for send in pending_sends {
            if retained.returning.contains(&send.session) {
                continue;
            }
            by_actor
                .entry((send.session, send.actor_instance))
                .or_default()
                .push(send);
        }
        for ((session_id, actor_instance), group) in by_actor {
            let Some((handle, _)) = adopted_candidates.iter().find(|(handle, session)| {
                session.id == session_id
                    && is_healthy_adopted_chat(handle)
                    && handle.surviving_once_actor() == Some(actor_instance)
            }) else {
                continue;
            };
            let names: Vec<String> = group.iter().map(|send| send.once_name.clone()).collect();
            let (taken_list, pending_list) = match handle.taken_and_pending(&names) {
                Ok(answer) => answer,
                Err(error) => {
                    tracing::warn!(
                        %error,
                        session = %session_id,
                        actor = %actor_instance,
                        "cannot query surviving helper for sending_retained claims"
                    );
                    continue;
                }
            };
            let mut taken_set: BTreeSet<String> = taken_list.into_iter().collect();
            let mut pending_set: BTreeSet<String> = pending_list.into_iter().collect();
            let mut rpc_failed = false;
            if !pending_set.is_empty() {
                let deadline = Instant::now() + Duration::from_millis(200);
                while !pending_set.is_empty() && Instant::now() < deadline {
                    std::thread::sleep(
                        Duration::from_millis(25)
                            .min(deadline.saturating_duration_since(Instant::now())),
                    );
                    let query: Vec<String> = pending_set.iter().cloned().collect();
                    match handle.taken_and_pending(&query) {
                        Ok((now_taken, still_pending)) => {
                            taken_set.extend(now_taken);
                            pending_set = still_pending.into_iter().collect();
                        }
                        Err(error) => {
                            tracing::warn!(
                                %error,
                                session = %session_id,
                                actor = %actor_instance,
                                "cannot re-check pending sending_retained claims with surviving helper"
                            );
                            rpc_failed = true;
                            break;
                        }
                    }
                }
            }
            if let Err(error) = handle.refresh_retained_state() {
                tracing::warn!(
                    %error,
                    session = %session_id,
                    actor = %actor_instance,
                    "cannot refresh retained helper state after querying sending_retained claims"
                );
                rpc_failed = true;
            }
            let current_retained_runs = handle.retained_runs();
            let still_healthy = is_healthy_adopted_chat(handle);
            for send in group {
                if taken_set.contains(&send.once_name) {
                    retained.sending_verdicts.insert(
                        (send.run, send.claim.claim_id),
                        crate::host::model::RetainedSendVerdict::Taken,
                    );
                    protected_runs
                        .entry(session_id)
                        .or_default()
                        .insert(send.run);
                } else if pending_set.contains(&send.once_name)
                    || current_retained_runs.contains(&send.run)
                {
                    retained.sending_verdicts.insert(
                        (send.run, send.claim.claim_id),
                        crate::host::model::RetainedSendVerdict::Pending,
                    );
                    protected_runs
                        .entry(session_id)
                        .or_default()
                        .insert(send.run);
                } else if !rpc_failed && still_healthy {
                    retained.sending_verdicts.insert(
                        (send.run, send.claim.claim_id),
                        crate::host::model::RetainedSendVerdict::Untaken,
                    );
                }
            }
        }
    }
    for (handle, source) in actors {
        let bound = registry.as_ref().and_then(|registry| {
            match registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .agent_for_session(source.id)
                .ok()??
                .session?
            {
                crate::agent_execution::HostedSession::Chat(bound)
                    if crate::agent_execution::same_chat_process(&bound, &source) =>
                {
                    Some(bound)
                }
                _ => None,
            }
        });
        let mut aliases = vec![source.clone()];
        for alias in confirmed_projection(&handle, &source)
            .into_iter()
            .chain(bound)
        {
            if !aliases.contains(&alias) {
                aliases.push(alias);
            }
        }
        let aliases = aliases
            .into_iter()
            .map(crate::agent_execution::HostedSession::Chat)
            .collect::<Vec<_>>();
        let mut runs: BTreeSet<crate::model::RunId> = handle.retained_runs().into_iter().collect();
        if let Some(protected) = protected_runs.get(&source.id) {
            runs.extend(protected.iter().copied());
        }
        for run in runs {
            retained
                .runs
                .extend(aliases.iter().map(|alias| (run, alias.clone())));
        }
        retained.actors.extend(aliases);
    }
    for (handle, mut session) in adopted_candidates {
        if is_healthy_adopted_chat(&handle) {
            session.launch.session_id = handle.session_id();
            session.native_continuity = handle.native_continuity();
            retained
                .adopted_chats
                .push(crate::host::model::AdoptedChat {
                    session: crate::agent_execution::HostedSession::Chat(session),
                    actor: handle.actor_identity().map(|identity| identity.instance),
                });
        }
    }
    retained.runs.extend(held_runs(host, registry.as_ref()));
    retained
}

fn abandoned_pending_launch_actors(
    proof: &HostSessionProof,
    registry: &crate::host::agent_execution::SharedRegistry,
    occupied_sessions: &BTreeSet<TerminalId>,
) -> BTreeSet<uuid::Uuid> {
    let pending = match registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .pending_launch_native_actor_ownerships()
    {
        Ok(pending) => pending,
        Err(error) => {
            tracing::warn!(%error, "pending launch actor census could not be read; leaving unstarted launches conservative");
            return BTreeSet::new();
        }
    };
    let mut abandoned = BTreeSet::new();
    for ownership in pending {
        if !ownership.is_pending() || occupied_sessions.contains(&ownership.source().id) {
            continue;
        }
        let owner = ownership.owner();
        let gone = if !owner.boot.as_str().is_empty() && owner.boot != proof.boot_id {
            // An earlier kernel boot cannot still host this uninstalled helper.
            true
        } else if owner.boot == proof.boot_id {
            matches!(
                Handle::inspect_retained_retirement(owner, proof),
                Ok(RetirementInspection::ExitedUnproved)
            ) && Handle::inspect_abandoned_actor(owner, proof).unwrap_or(false)
        } else {
            false
        };
        if gone {
            abandoned.insert(ownership.actor());
        }
    }
    abandoned
}

fn scan_holder_directories(boot: &crate::model::BootId) -> (BTreeSet<TerminalId>, bool) {
    use crate::daemon::holder_registry::{self, Kind};
    let mut occupied = BTreeSet::new();
    let mut ok = true;
    for kind in [Kind::Native, Kind::Terminal] {
        let Ok(directory) = holder_registry::directory(kind) else {
            ok = false;
            continue;
        };
        let (dir_occupied, dir_ok) = scan_holder_directory(&directory, kind, boot);
        occupied.extend(dir_occupied);
        ok &= dir_ok;
    }
    (occupied, ok)
}

fn scan_holder_directory(
    directory: &std::path::Path,
    kind: crate::daemon::holder_registry::Kind,
    boot: &crate::model::BootId,
) -> (BTreeSet<TerminalId>, bool) {
    let mut entries_by_id: BTreeMap<TerminalId, Vec<String>> = BTreeMap::new();
    let mut ok = true;
    match std::fs::read_dir(directory) {
        Ok(entries) => {
            for entry in entries {
                match entry {
                    Ok(entry) => {
                        let name = entry.file_name();
                        let Some(name) = name.to_str() else {
                            ok = false;
                            continue;
                        };
                        if let Some(id) = parse_holder_entry_terminal_id(name) {
                            entries_by_id.entry(id).or_default().push(name.to_owned());
                        }
                    }
                    Err(_) => {
                        ok = false;
                    }
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => {
            ok = false;
        }
    }
    let mut occupied = BTreeSet::new();
    for (id, names) in entries_by_id {
        if !holder_entry_proven_dead(directory, kind, boot, id, &names) {
            occupied.insert(id);
        }
    }
    (occupied, ok)
}

/// Whether every artifact for `id` in `directory` is proved to be a dead
/// holder record (and optional stopped socket) left after a killed helper,
/// with no surviving process or extra artifact. Any bare socket without a
/// `<id>.json` record, any `<id>.*` artifact other than `<id>.json` (such as
/// exit notes, typed ledgers, frozen journals, or unknown files), any live
/// listener, surviving process, or unreadable evidence fails closed (`false`).
/// (`.closed` receipts are named `<id>-<pid>-<start>.closed` and are not
/// matched by `parse_holder_entry_terminal_id`.)
fn holder_entry_proven_dead(
    directory: &std::path::Path,
    kind: crate::daemon::holder_registry::Kind,
    boot: &crate::model::BootId,
    id: TerminalId,
    names: &[String],
) -> bool {
    use crate::daemon::holder_registry;
    let socket_name = id.to_string();
    let record_name = format!("{socket_name}.json");
    let mut has_socket = false;
    let mut has_record = false;
    for name in names {
        if *name == socket_name {
            has_socket = true;
        } else if *name == record_name {
            has_record = true;
        } else {
            return false;
        }
    }
    // Both native holders spawn their provider before writing `<id>.json`, so
    // a bare socket without a record carries neither boot ID nor process
    // identities and must fail closed.
    if !has_record {
        return false;
    }
    let socket = holder_registry::socket(directory, id);
    let Ok(Some(record)) = holder_registry::execution_record(&socket) else {
        return false;
    };
    if !record.supported_version() || record.kind != kind || record.terminal != id {
        return false;
    }
    let current_boot = boot.as_str();
    let recorded_boot = record.boot.as_str();
    if current_boot.is_empty()
        || current_boot.len() > 128
        || current_boot != current_boot.trim()
        || recorded_boot.is_empty()
        || recorded_boot.len() > 128
        || recorded_boot != recorded_boot.trim()
    {
        return false;
    }
    if has_socket && !holder_socket_is_stopped(&socket) {
        return false;
    }
    if record.boot != *boot {
        return true;
    }
    if record.application != crate::instance::APPLICATION_ID {
        return false;
    }
    chat::runtime::retained_actor_abandoned(&record.holder, &record.root).unwrap_or(false)
}

/// Nonblocking, inode-checked probe proving a holder socket path is owned by
/// this user and has no active listener.
fn holder_socket_is_stopped(socket: &std::path::Path) -> bool {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let meta = match std::fs::symlink_metadata(socket) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return true,
        Err(_) => return false,
    };
    if !meta.file_type().is_socket() || meta.uid() != crate::daemon::current_uid() {
        return false;
    }
    let dev = meta.dev();
    let ino = meta.ino();
    let stopped = crate::daemon::holder_registry::with_socket_address(socket, move |address| {
        match crate::agent::observe::socket::connect(address, dev, ino) {
            Ok(_) => Ok(false),
            Err(error) if error.not_listening => Ok(true),
            Err(error) => Err(std::io::Error::other(String::from(error))),
        }
    })
    .unwrap_or(false);
    if !stopped {
        return false;
    }
    match std::fs::symlink_metadata(socket) {
        Ok(after) => after.dev() == dev && after.ino() == ino,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

fn parse_holder_entry_terminal_id(name: &str) -> Option<TerminalId> {
    if name.starts_with('.') {
        return None;
    }
    name.split('.').next()?.parse().ok()
}

/// The chats that the start left with a helper that lives, to be asked again.
fn returning_chats(host: &SharedHost) -> std::collections::BTreeSet<TerminalId> {
    use crate::daemon::holder_registry::Kind;
    let returning = host.lifecycle().taking_up().still_returning(host);
    let chats = returning
        .into_iter()
        .filter(|(kind, _)| *kind == Kind::Native);
    chats.map(|(_, id)| id).collect()
}

/// The runs each agent held by itself owns, paired with every descriptor its
/// conversation goes by. The durable binding is read here rather than when the
/// hold began, because the registry may only have opened since.
fn held_runs(
    host: &SharedHost,
    registry: Option<&crate::host::agent_execution::SharedRegistry>,
) -> Vec<(crate::model::RunId, crate::agent_execution::HostedSession)> {
    use crate::agent_execution::HostedSession;
    let agents = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        state
            .held_agents()
            .map(|(id, held)| (id, held.clone()))
            .collect::<Vec<_>>()
    };
    let mut retained = Vec::new();
    for (id, held) in agents {
        let registry = registry.map(|registry| registry.lock().unwrap_or_else(|p| p.into_inner()));
        let agent = registry
            .as_ref()
            .and_then(|registry| registry.agent_for_session(id).ok()?);
        let bound = agent.as_ref().and_then(|agent| match &agent.session {
            Some(HostedSession::Chat(bound))
                if held
                    .sources
                    .iter()
                    .any(|source| crate::agent_execution::same_chat_process(bound, source)) =>
            {
                Some(bound.clone())
            }
            _ => None,
        });
        // Its helper could not say which runs it owns, but the relaunch this
        // agent's console owes is durable evidence that it still has them.
        let runs = held.runs.unwrap_or_else(|| {
            registry
                .as_ref()
                .zip(agent.as_ref())
                .and_then(|(registry, agent)| registry.unfinished_agent_runs(agent.id).ok())
                .unwrap_or_default()
                .into_iter()
                .map(|run| run.id)
                .collect()
        });
        let mut sources = held.sources;
        if let Some(bound) = bound
            && !sources.contains(&bound)
        {
            sources.push(bound);
        }
        for run in runs {
            retained.extend(
                sources
                    .iter()
                    .map(|source| (run, HostedSession::Chat(source.clone()))),
            );
        }
    }
    retained
}

/// Boot records each known loss before deciding which accepted runs remain
/// protected by the surviving actor. A loss that cannot commit yet, because its
/// confirmed conversation cannot be published, its owner cannot be
/// authenticated or the helper cannot be reached, holds back only that actor:
/// the helper keeps the loss unacknowledged, its affected runs stay retained
/// and so protected, and the outcome broker retries it as it retries any
/// uncommitted outcome. Recovery continues for every other actor and pane.
pub(in crate::host) fn reconcile_startup_losses(host: &SharedHost) -> Result<(), String> {
    let actors = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        state
            .chats
            .values()
            .filter_map(|record| {
                record
                    .handle()
                    .actor_identity()
                    .map(|identity| SemanticTarget {
                        handle: record.handle(),
                        source: record.session(),
                        identity,
                        notifications: state.services.notifications(),
                    })
            })
            .collect::<Vec<_>>()
    };
    // Without the shared model no loss can be committed; each helper retains
    // its losses for the daemon that can, as it does for one not committed yet.
    let Ok(registry) = crate::host::agent_execution::registry(host) else {
        return Ok(());
    };
    crate::host::state::side_by_side::each(&actors, |target| {
        finish_startup_loss(host, &registry, target);
    });
    Ok(())
}

/// Reconcile any startup continuity loss for the single hosted retained actor
/// `session_id`, without polling unrelated actors.
pub(in crate::host) fn reconcile_startup_loss_for(
    host: &SharedHost,
    session_id: TerminalId,
) -> Result<(), String> {
    let target = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let Some(record) = state.chats.get(&session_id) else {
            return Ok(());
        };
        let Some(identity) = record.handle().actor_identity() else {
            return Ok(());
        };
        SemanticTarget {
            handle: record.handle(),
            source: record.session(),
            identity,
            notifications: state.services.notifications(),
        }
    };
    let Ok(registry) = crate::host::agent_execution::registry(host) else {
        return Ok(());
    };
    finish_startup_loss(host, &registry, &target);
    Ok(())
}

fn finish_startup_loss(
    host: &SharedHost,
    registry: &crate::host::agent_execution::SharedRegistry,
    target: &SemanticTarget,
) {
    if let Err(error) = reconcile_startup_loss(host, registry, target) {
        tracing::warn!(id = %target.source.id, %error,
            "retained continuity loss is not committed yet; the helper retains it for the outcome broker");
        wake(host, target.source.id);
    }
}

pub(super) fn reconcile_startup_loss(
    host: &SharedHost,
    registry: &crate::host::agent_execution::SharedRegistry,
    target: &SemanticTarget,
) -> Result<(), String> {
    let SemanticTarget {
        handle,
        source,
        identity,
        ..
    } = target;
    handle.refresh_retained_state()?;
    let Some(loss) = handle.continuity_loss() else {
        return Ok(());
    };
    let execution = !loss.affected_runs.is_empty();
    if execution {
        // The loss settles runs; their conversation must be durable.
        persist_confirmed_identity(host, target, registry)?;
    }
    let mut execution_owner = None;
    let owner = capture_execution_owner(
        registry,
        handle,
        identity,
        source,
        execution,
        &mut execution_owner,
    )?;
    let required = target.required_identity(execution, None);
    let (changed, freed) = {
        let mut registry = lock_for_owner_check(registry);
        require_execution_owner(&registry, owner, execution, || {
            target.confirmed_projection()
        })?;
        require_published_identity(&registry, identity.instance, required.as_deref())?;
        registry.commit_native_actor_loss_with_provider_end(
            identity.instance,
            &identity.record,
            source,
            &loss.affected_runs,
            &loss.reason,
            chat::now_ms().unwrap_or(0),
            handle.provider_confirmed_stopped(),
        )?
    };
    if changed {
        crate::host::agent_execution::announce(host, registry);
    } else if freed {
        crate::host::agent_execution::wake_slot_waiters(host);
    }
    target
        .require_current(host)
        .map_err(|_| "Retained startup ownership changed before loss acknowledgement")?;
    handle.ack_continuity_loss(loss.id)
}

/// A completed task from a previous kernel boot is saved history, not ownership
/// of a current cleanup-only helper using the same saved allocation. Archive
/// only an already removed presentation, before orphan adoption consults it.
pub(in crate::host) fn reconcile_previous_boot_history(host: &SharedHost) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(30);
    let (proof, registry) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let Some(registry) = state.services.execution_registry() else {
            // A damaged model still permits exact orphan-terminal recovery.
            // Preserve native history until its registry can be opened; do not
            // prevent the recovery-only listener from exposing checked Close.
            return Ok(());
        };
        (state.proof().clone(), registry)
    };
    let mut after = None;
    loop {
        let page = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .native_actor_ownerships_in(after, 128, ActorCensus::Boot(&proof.boot_id))?;
        if page.is_empty() {
            return Ok(());
        }
        for ownership in page {
            after = Some(ownership.actor());
            if Instant::now() >= deadline {
                tracing::warn!(
                    "Historical execution inspection reached its startup budget; remaining records were preserved"
                );
                return Ok(());
            }
            if !ownership.is_pending() || ownership.owner().boot != proof.boot_id {
                continue;
            }
            match registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .has_previous_boot_execution(ownership.source().id, &proof.boot_id)
            {
                Ok(true) => {}
                Ok(false) => continue,
                Err(error) => {
                    // A later release may have written it. The service starts
                    // all the same, and nothing of it is archived.
                    tracing::warn!(actor=%ownership.actor(), %error, "A historical execution can't be read; original records preserved");
                    continue;
                }
            }
            let inspection = match Handle::inspect_remote_until(
                ownership.owner(),
                proof.clone(),
                deadline,
            ) {
                Ok(inspection) => inspection,
                Err(error) => {
                    tracing::warn!(actor=%ownership.actor(), %error, "Historical execution cleanup could not authenticate its helper; original records preserved");
                    continue;
                }
            };
            if inspection.identity.instance != ownership.actor()
                || !inspection.identity.record.same_holder(ownership.owner())
                || !ownership.source().names_one_of(
                    inspection
                        .previous_sources
                        .iter()
                        .chain([&inspection.source]),
                )
                || ownership.scope()
                    != inspection
                        .launch_account_scope
                        .as_ref()
                        .map_err(String::as_str)
                || !inspection.state.close.completed
                || !inspection.state.close.exited
                || !inspection.state.installed
                || inspection.state.owns_work
                || inspection.state.outbox_ack != inspection.state.outbox_latest
                || inspection.state.continuity_loss.is_some()
            {
                continue;
            }
            // Reattach only for cleanup. This republishes the already closed
            // snapshot under our authenticated epoch, without provider input.
            let handle = match Handle::adopt_remote_for_close(
                ownership.owner(),
                inspection.source.clone(),
                proof.clone(),
                |_| {},
            ) {
                Ok(handle) => handle,
                Err(error) => {
                    tracing::warn!(actor=%ownership.actor(), %error, "Historical helper cleanup remains retryable");
                    continue;
                }
            };
            if handle.actor_identity().as_ref() != Some(&inspection.identity)
                || handle.launch_account_scope() != ownership.scope()
                || !handle.retained_close_proved(&inspection.source, &proof)?
            {
                continue;
            }
            let current = {
                let state = host.lock().unwrap_or_else(|p| p.into_inner());
                !state.shutting_down()
                    && state.proof() == &proof
                    && !state.chats.contains_key(&ownership.source().id)
            };
            if !current {
                continue;
            }
            let mut issued = inspection.previous_sources;
            issued.push(inspection.source.clone());
            let archived = registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .archive_previous_boot_execution(
                    &ownership,
                    &proof.boot_id,
                    &issued,
                    &inspection.source,
                )
                .unwrap_or_else(|error| {
                    tracing::warn!(actor=%ownership.actor(), %error, "Historical execution cleanup remains retryable");
                    false
                });
            if archived {
                // Retire performs the existing final semantic ACK/real exit
                // checks. Archival supplied no alias or execution authority.
                if let Err(error) = publish_retirement(host, &handle, &inspection.source) {
                    tracing::warn!(actor=%ownership.actor(), %error, "Historical task was archived; authenticated helper journal remains for cleanup retry");
                } else {
                    crate::host::agent_execution::retired(host, &inspection.source)?;
                }
            }
        }
    }
}

/// What one collection pass of ended actors carries to the next.
#[derive(Default)]
pub(in crate::host) struct EndedActorCollection {
    /// Actors the last inventory found unreferenced; a later pass collects them.
    unreferenced: std::collections::BTreeSet<uuid::Uuid>,
    /// Actors the last inventory found named by something saved.
    referenced: std::collections::BTreeSet<uuid::Uuid>,
    /// When that inventory was read.
    read_at: Option<Instant>,
}

/// A saved pane or agent stops naming an allocation rarely, so an inventory
/// that cleared nothing is read again only after this long.
pub(super) const REFERENCED_RECHECK: Duration = Duration::from_secs(24 * 60 * 60);

/// Collect the census rows of ended actors that no saved pane, agent or
/// update record names, removing this boot's runtime receipts first, and
/// return how many rows it removed. Window stores keep closed conversations,
/// which can be reopened under their original allocation, so those count as
/// saved. An actor must be found unreferenced by two passes in a row.
pub(in crate::host) fn collect_ended_actors(
    host: &SharedHost,
    model: &crate::host::model::Registry,
    pass: &mut EndedActorCollection,
) -> Result<usize, String> {
    if host.lifecycle().shutting_down()
        || host.startup_state() != crate::terminal_ipc::StartupState::Ready
    {
        return Ok(0);
    }
    let Some(evidence) = host.upgrade_evidence() else {
        return Ok(0);
    };
    let proof = host.proof().clone();
    let ended = model.ended_native_actors(&proof.boot_id)?;
    let fresh = pass
        .read_at
        .is_some_and(|read| read.elapsed() < REFERENCED_RECHECK);
    if pass.unreferenced.is_empty()
        && fresh
        && ended
            .iter()
            .all(|actor| pass.referenced.contains(&actor.actor))
    {
        return Ok(0);
    }
    // An update in progress can still bring back sessions it carries.
    if evidence.load()?.is_some() {
        return Ok(0);
    }
    let sequence = model.saved_session_inventory_sequence()?;
    let mut saved = model.retained_session_inventory()?;
    if !crate::host::notifications::orphaned::include_update_records(&evidence, &mut saved)? {
        // An archive that can't be decoded may name any of these, and what
        // goes with one can be the last record of its conversation's ID or of
        // input it never sent.
        pass.referenced = ended.iter().map(|actor| actor.actor).collect();
        pass.unreferenced.clear();
        pass.read_at = Some(Instant::now());
        return Ok(0);
    }
    pass.referenced = ended
        .iter()
        .filter(|actor| saved.contains(&actor.allocation))
        .map(|actor| actor.actor)
        .collect();
    pass.read_at = Some(Instant::now());
    let collectable =
        crate::host::model::collectable_native_actors(ended, &saved, &mut pass.unreferenced);
    // Receipts go before their rows, so a model that changed meanwhile must
    // not lose a receipt whose row it then keeps.
    if collectable.is_empty() || model.saved_session_inventory_sequence()? != sequence {
        return Ok(0);
    }
    let mut actors = Vec::new();
    for actor in collectable {
        if let Some(ownership) = &actor.owner {
            // A receipt that cannot be removed keeps its row. It is tried
            // again only with the next full inventory, so one such actor does
            // not make every pass read every window store.
            if let Err(error) = Handle::remove_retired_receipts(ownership.owner(), &proof) {
                tracing::debug!(actor = %actor.actor, %error, "retired actor receipts kept");
                pass.unreferenced.remove(&actor.actor);
                pass.referenced.insert(actor.actor);
                continue;
            }
        }
        actors.push(actor.actor);
    }
    let removed = model.collect_native_actors(&proof.boot_id, sequence, &actors)?;
    for actor in &removed {
        pass.unreferenced.remove(actor);
    }
    Ok(removed.len())
}

/// Release the transcripts that this boot's retired actors keep in their final
/// receipts, and return the bytes released.
///
/// Only actors whose retirement the registry has committed are touched, and
/// the receipt itself stays: a resume later in this boot authenticates the
/// retirement through it. Runs beside the daemon, so it takes the host and
/// registry locks only to read the roster, never across file work.
pub(in crate::host) fn compact_retired_receipts(host: &SharedHost) -> Result<u64, String> {
    let proof = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state.shutting_down() {
            return Ok(0);
        }
        state.proof().clone()
    };
    let registry = crate::host::agent_execution::registry(host)?;
    let mut released = 0u64;
    let mut after = None;
    loop {
        let retired = {
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            let page = registry.native_actor_ownerships_in(
                after,
                128,
                ActorCensus::Boot(&proof.boot_id),
            )?;
            let Some(last) = page.last() else {
                return Ok(released);
            };
            after = Some(last.actor());
            page.into_iter()
                .filter(|ownership| ownership.owner().boot == proof.boot_id)
                .filter_map(
                    |ownership| match registry.native_actor_retirement(ownership.actor()) {
                        Ok(Some(_)) => Some(ownership.owner().clone()),
                        Ok(None) => None,
                        // One unreadable row keeps only its own receipt whole.
                        Err(error) => {
                            tracing::debug!(actor = %ownership.actor(), %error, "retirement unreadable; receipt kept whole");
                            None
                        }
                    },
                )
                .collect::<Vec<_>>()
        };
        for owner in retired {
            match Handle::compact_retired_receipt(&owner, &proof) {
                Ok(bytes) => released = released.saturating_add(bytes),
                Err(error) => {
                    tracing::debug!(terminal = %owner.terminal, %error, "retired receipt kept whole");
                }
            }
        }
    }
}

fn require_daemon_lease(
    host: &SharedHost,
    proof: &HostSessionProof,
    message: &str,
) -> Result<(), String> {
    let paths = crate::daemon::RuntimePaths::discover().map_err(|error| error.to_string())?;
    if crate::daemon::lease_owner(&paths.lock, proof).map_err(|error| error.to_string())?
        != std::process::id()
        || {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            state.shutting_down() || state.proof() != proof
        }
    {
        return Err(message.into());
    }
    Ok(())
}

/// Finish a durable retirement whose helper completed before the prior daemon
/// could commit its registry receipt. No attachment or provider is created.
/// A missing receipt remains unknown; a roster row alone never proves closure.
pub(in crate::host) fn reconcile_retired_actors(host: &SharedHost) -> Result<(), String> {
    let proof = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state.shutting_down() {
            return Err("Daemon shutdown interrupted retained retirement reconciliation".into());
        }
        state.proof().clone()
    };
    // A daemon without its shared model has no receipts to commit; each
    // retirement stays unknown until a daemon that can open it reconciles it.
    let Ok(registry) = crate::host::agent_execution::registry(host) else {
        return Ok(());
    };
    let returning = returning_chats(host);
    let mut after = None;
    loop {
        let page = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .native_actor_ownerships_in(after, 128, ActorCensus::Boot(&proof.boot_id))?;
        if page.is_empty() {
            return Ok(());
        }
        for ownership in page {
            after = Some(ownership.actor());
            // Runtime receipts from another boot are unavailable evidence, not
            // authority to declare that historical owner retired.
            if ownership.owner().boot != proof.boot_id {
                continue;
            }
            let retired = {
                let store = registry.lock().unwrap_or_else(|p| p.into_inner());
                match store.native_actor_retirement(ownership.actor())? {
                    Some(retired) => {
                        let needs_stop = store.needs_stop_chat_process(retired.source())?;
                        Some((retired, needs_stop))
                    }
                    None => None,
                }
            };
            if let Some((retired, needs_stop)) = retired {
                // A crash can follow receipt commit but precede capability
                // retirement. The existing process-identity CAS preserves any
                // newer authority; this grants no execution from an archive.
                // Every ordinary daemon stop leaves such a receipt, so finish
                // only the process end here: closing the agent or its pane
                // would undo the resumable stop. An explicit Close interrupted
                // between its receipt and registry commit stays open but
                // closable, since the receipt proves its process ended.
                if needs_stop
                    || host
                        .chat_presentation()
                        .completed_execution_instance_for_process(retired.source())
                        .is_some()
                {
                    crate::host::agent_execution::stopped(host, retired.source())?;
                }
                continue;
            }
            let retirement = match inspect_or_retire_dead_discovery(ownership.owner(), &proof) {
                Ok(retirement) => retirement,
                Err(error) => {
                    require_daemon_lease(
                        host,
                        &proof,
                        "Daemon ownership changed during retained retirement reconciliation",
                    )?;
                    tracing::warn!(
                        actor = %ownership.actor(),
                        %error,
                        "Retained retirement receipt could not be inspected; exact ownership remains retained"
                    );
                    continue;
                }
            };
            if matches!(retirement, RetirementInspection::ExitedUnproved) {
                if ownership.is_pending() {
                    let id = ownership.source().id;
                    let owned_by_daemon = {
                        let state = host.lock().unwrap_or_else(|p| p.into_inner());
                        if state.shutting_down() || state.proof() != &proof {
                            return Err(
                                "Daemon ownership changed during retained retirement reconciliation"
                                    .into(),
                            );
                        }
                        state.native_actor_startups.contains_key(&id)
                            || state.chat_spawning.contains_key(&id)
                            || state.chats.contains_key(&id)
                    };
                    // Keep the census row while any agent, launch or pane still
                    // names this allocation, so close and resume checks retain
                    // owner evidence instead of falling back to an unproved loss.
                    let named = owned_by_daemon || {
                        let store = registry.lock().unwrap_or_else(|p| p.into_inner());
                        store.agent_for_session(id)?.is_some()
                            || store.has_agent_launch_for_session(id)?
                            || store.chat_pane_descriptor(id)?.is_some()
                    };
                    if !named {
                        match Handle::inspect_abandoned_actor(ownership.owner(), &proof) {
                            Ok(true) => {
                                let identity = chat::runtime::ActorIdentity {
                                    instance: ownership.actor(),
                                    record: ownership.owner().clone(),
                                };
                                let forgotten = registry
                                    .lock()
                                    .unwrap_or_else(|p| p.into_inner())
                                    .forget_uninstalled_native_actor_checked(
                                        &identity,
                                        ownership.source(),
                                    );
                                match forgotten {
                                    Ok(()) => {
                                        if let Err(error) =
                                            chat::native_holder::retire_abandoned(ownership.owner())
                                        {
                                            tracing::warn!(
                                                actor = %ownership.actor(),
                                                %error,
                                                "Abandoned uninstalled helper record was not retired"
                                            );
                                        }
                                        continue;
                                    }
                                    Err(ActorMutationError::Storage(error)) => return Err(error),
                                    Err(ActorMutationError::ActorLocal(error)) => {
                                        require_daemon_lease(
                                            host,
                                            &proof,
                                            "Daemon ownership changed during retained retirement reconciliation",
                                        )?;
                                        tracing::warn!(
                                            actor = %ownership.actor(),
                                            %error,
                                            "Pending uninstalled actor was not forgotten; exact ownership remains retained"
                                        );
                                        continue;
                                    }
                                }
                            }
                            Ok(false) => {}
                            Err(error) => {
                                require_daemon_lease(
                                    host,
                                    &proof,
                                    "Daemon ownership changed during retained retirement reconciliation",
                                )?;
                                tracing::warn!(
                                    actor = %ownership.actor(),
                                    %error,
                                    "Pending actor abandonment could not be confirmed; exact ownership remains retained"
                                );
                                continue;
                            }
                        }
                    }
                }
                // This actor remains unavailable, but its unproved exit does
                // not make unrelated agents or daemon startup unavailable.
                // Do not enter the live cleanup branch or commit retirement.
                tracing::warn!(actor=%ownership.actor(), "Retained helper exited without verified retirement; exact ownership remains retained");
                if Handle::inspect_abandoned_actor(ownership.owner(), &proof).unwrap_or(false) {
                    crate::host::agent_execution::note_interrupted_provider_ended(
                        host,
                        ownership.source(),
                    );
                }
                continue;
            }
            if matches!(retirement, RetirementInspection::Running) {
                // Ordinary orphan recovery had its opportunity first. A durable
                // Pending row left without a HOST record is cleanup-only, even
                // when its Agent was closed or its captured home was replaced.
                // Re-read phase after any normal recovery/promotion and never
                // turn this census into permission to send provider input.
                // One that didn't answer has yet to have that opportunity.
                let pending = ownership.is_pending()
                    && !returning.contains(&ownership.source().id)
                    && registry
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .native_actor_ownership(ownership.actor())?
                        .is_some_and(|current| current.is_pending());
                if !pending {
                    continue;
                }
                let attached = host
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .chats
                    .values()
                    .any(|record| {
                        record
                            .handle()
                            .actor_identity()
                            .is_some_and(|identity| identity.instance == ownership.actor())
                    });
                if !attached
                    && let Err(error) =
                        close_unattached(host, ownership.source(), Some(ownership.owner().clone()))
                {
                    // Actor-local notification/retirement failures keep the
                    // same durable intent and close-only retry owner. They
                    // must not make unrelated native chats or the daemon
                    // unavailable. Unknown census/global lease failures
                    // still stop reconciliation instead of defaulting away.
                    let current = registry
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .native_actor_ownership(ownership.actor())?
                        .ok_or("Pending cleanup lost its durable ownership intent")?;
                    if current != ownership {
                        return Err(
                            "Pending ownership changed during failed cleanup reconciliation".into(),
                        );
                    }
                    require_daemon_lease(
                        host,
                        &proof,
                        "Daemon ownership changed during pending cleanup reconciliation",
                    )?;
                    let diagnostic = error.chars().take(1024).collect::<String>();
                    tracing::warn!(actor=%ownership.actor(), error=%diagnostic,
                            "Pending retained actor cleanup remains retryable; durable ownership was preserved");
                }
                continue;
            }
            // Execution exit and parent wait collection are distinct. Only the
            // authenticated capsule, never the holder's numeric PID lifetime,
            // authorizes consuming this exact final publication.
            let RetirementInspection::Verified(verified) = retirement else {
                unreachable!("running and unproved retirements were handled above")
            };
            let receipt = verified.receipt();
            if receipt.identity.instance != ownership.actor()
                || !receipt.identity.record.same_holder(ownership.owner())
                || !ownership
                    .source()
                    .names_one_of(receipt.previous_sources.iter().chain([&receipt.source]))
                || match (ownership.scope(), receipt.launch_account_scope.as_ref()) {
                    (Ok(old), Ok(new)) => old != new,
                    (Err(old), Err(new)) => old != new.as_str(),
                    _ => true,
                }
            {
                tracing::warn!(
                    actor = %ownership.actor(),
                    "Retired helper receipt changed its durable actor, source or captured account; exact ownership remains retained"
                );
                continue;
            }
            let attached = {
                let state = host.lock().unwrap_or_else(|p| p.into_inner());
                if state.shutting_down() || state.proof() != &proof {
                    return Err(
                        "Daemon ownership changed while reconciling a retired helper".into(),
                    );
                }
                state.chats.values().any(|record| {
                    record
                        .handle()
                        .actor_identity()
                        .is_some_and(|identity| identity.instance == ownership.actor())
                })
            };
            if attached {
                // Startup attached this helper to finish its exit and gave up
                // before the helper did. Finish it through its attachment.
                // One that still fails holds back only its own conversation,
                // whose resume tries again.
                match finish_retired_cleanup(host, ownership.owner().terminal) {
                    Ok(true) => {}
                    Ok(false) => {
                        tracing::warn!(actor=%ownership.actor(), "A retired helper is still attached; its retirement was left uncommitted");
                    }
                    Err(error) => {
                        tracing::warn!(actor=%ownership.actor(), %error, "A retired helper's exit could not be finished; its pane retries it");
                    }
                }
                continue;
            }
            let committed = registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .commit_native_actor_retirement_checked(
                    ownership.actor(),
                    ownership.owner(),
                    &receipt.source,
                    receipt
                        .launch_account_scope
                        .as_ref()
                        .map_err(String::as_str),
                    receipt.confirmed_session.as_deref(),
                );
            match committed {
                Ok(()) => {}
                Err(ActorMutationError::Storage(error)) => return Err(error),
                Err(ActorMutationError::ActorLocal(error)) => {
                    require_daemon_lease(
                        host,
                        &proof,
                        "Daemon ownership changed while reconciling a retired helper",
                    )?;
                    tracing::warn!(
                        actor = %ownership.actor(),
                        %error,
                        "Retired helper receipt could not be committed; exact ownership remains retained"
                    );
                    continue;
                }
            }
            // The receipt proves the process ended. Record that like any other
            // stop, so its agent stays open and a resumed successor can adopt
            // it this boot, not only after the next startup.
            crate::host::agent_execution::stopped(host, &receipt.source)?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        agent_execution::{Destination, HostedSession, Origin, Spec, Submit, Surface, Target},
        daemon::holder_registry::{self as holders, Kind, Process, Record},
        model::{
            BootId, HostIncarnation, HostSessionId, HostSessionProof, LaunchRecipe, ProjectKind,
        },
        workspace_model::ModelEdit,
    };

    #[test]
    fn scan_holder_directory_distinguishes_dead_artifacts_from_live_and_unproved_holders() {
        let dir = crate::fixture_tempdir().unwrap();
        crate::secure_file::prepare_private_directory(dir.path()).unwrap();
        let current_boot = BootId::new("boot-current");
        let previous_boot = BootId::new("boot-previous");

        let mut child = std::process::Command::new("/bin/cat")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let ended = Process::read(child.id() as i32).unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        let alive = Process::read(std::process::id() as i32).unwrap();

        let make_record = |terminal, boot: &BootId, process: &Process| Record {
            version: 4,
            build: None,
            kind: Kind::Native,
            application: crate::instance::APPLICATION_ID.into(),
            boot: boot.clone(),
            terminal,
            holder: process.clone(),
            root: process.clone(),
        };

        // 1. Dead bare socket without `<id>.json` -> fail closed (provider may
        //    have been spawned before `<id>.json` was written).
        let dead_bare_socket = TerminalId::new();
        drop(holders::bind(&holders::socket(dir.path(), dead_bare_socket)).unwrap());

        // 2. Live bare socket (listener still active) -> occupied.
        let live_bare_socket = TerminalId::new();
        let _live_listener = holders::bind(&holders::socket(dir.path(), live_bare_socket)).unwrap();

        // 3. Regular file at socket name (not a Unix socket) -> fail closed (occupied).
        let regular_file = TerminalId::new();
        std::fs::write(holders::socket(dir.path(), regular_file), b"not-a-socket").unwrap();

        // 4. Dead record accompanied by an extra artifact -> fail closed.
        let with_extra_artifact = TerminalId::new();
        drop(holders::bind(&holders::socket(dir.path(), with_extra_artifact)).unwrap());
        make_record(with_extra_artifact, &previous_boot, &ended)
            .create(dir.path())
            .unwrap();
        std::fs::write(
            dir.path().join(format!("{with_extra_artifact}.exit")),
            b"exit-note",
        )
        .unwrap();

        // 5. Earlier-boot record + dead socket -> proven dead across reboot.
        let earlier_boot = TerminalId::new();
        drop(holders::bind(&holders::socket(dir.path(), earlier_boot)).unwrap());
        make_record(earlier_boot, &previous_boot, &alive)
            .create(dir.path())
            .unwrap();

        // 6. Live same-boot record + live socket -> occupied.
        let live_record = TerminalId::new();
        let _live_record_listener =
            holders::bind(&holders::socket(dir.path(), live_record)).unwrap();
        make_record(live_record, &current_boot, &alive)
            .create(dir.path())
            .unwrap();

        // 7. Dead same-boot record + dead socket -> proven dead on Linux, fail-closed on macOS.
        let dead_same_boot = TerminalId::new();
        drop(holders::bind(&holders::socket(dir.path(), dead_same_boot)).unwrap());
        make_record(dead_same_boot, &current_boot, &ended)
            .create(dir.path())
            .unwrap();

        // 8. Corrupt JSON record -> fail closed (occupied).
        let corrupt_record = TerminalId::new();
        std::fs::write(
            holders::socket(dir.path(), corrupt_record).with_extension("json"),
            b"{",
        )
        .unwrap();

        // 9. Unsupported record version -> fail closed (occupied).
        let unsupported_version = TerminalId::new();
        let mut future_record = make_record(unsupported_version, &previous_boot, &ended);
        future_record.version = 99;
        future_record.create(dir.path()).unwrap();

        // 10. Malformed boot ID (untrimmed whitespace) -> fail closed (occupied).
        let malformed_boot = TerminalId::new();
        make_record(malformed_boot, &BootId::new(" boot-previous "), &ended)
            .create(dir.path())
            .unwrap();

        let (occupied, ok) = scan_holder_directory(dir.path(), Kind::Native, &current_boot);
        assert!(ok);
        assert!(occupied.contains(&dead_bare_socket));
        assert!(occupied.contains(&live_bare_socket));
        assert!(occupied.contains(&regular_file));
        assert!(occupied.contains(&with_extra_artifact));
        assert!(!occupied.contains(&earlier_boot));
        assert!(occupied.contains(&live_record));
        assert!(occupied.contains(&corrupt_record));
        assert!(occupied.contains(&unsupported_version));
        assert!(occupied.contains(&malformed_boot));
        #[cfg(target_os = "linux")]
        assert!(!occupied.contains(&dead_same_boot));
        #[cfg(target_os = "macos")]
        assert!(occupied.contains(&dead_same_boot));
    }

    #[test]
    fn abandoned_pending_launch_actors_marks_previous_boot_and_skips_occupied() {
        let dir = crate::fixture_tempdir().unwrap();
        let mut registry =
            crate::host::model::Registry::at(&dir.path().join("model.sqlite3")).unwrap();
        let repository = dir.path().to_path_buf();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: repository.clone(),
                name: "Pending launch fixture".into(),
                kind: ProjectKind::Folder,
            })
            .unwrap();

        let old_proof = HostSessionProof {
            host_session_id: HostSessionId::new("host"),
            boot_id: BootId::new("boot-old"),
            host_incarnation: HostIncarnation::new("old"),
        };
        let new_proof = HostSessionProof {
            host_session_id: HostSessionId::new("host"),
            boot_id: BootId::new("boot-new"),
            host_incarnation: HostIncarnation::new("new"),
        };

        let mut register_launch = |key: &str, pending: bool| -> (TerminalId, uuid::Uuid) {
            let accepted = registry
                .submit_agent(
                    &Origin::User,
                    &Submit {
                        name: None,
                        destination: Destination::New(Spec {
                            provider: Provider::Claude,
                            account: None,
                            target: Target {
                                repository: repository.clone(),
                                directory: repository.clone(),
                                placement: None,
                            },
                            surface: Surface::Chat,
                            model: None,
                            permission_mode: None,
                            reasoning_effort: None,
                        }),
                        prompt: "Fixture prompt".into(),
                        idempotency_key: key.into(),
                    },
                    10,
                )
                .unwrap();
            let mut claim = registry
                .claim_agent_dispatch_staged(&accepted, &old_proof, 11)
                .unwrap()
                .unwrap();
            let sid = TerminalId::new();
            let session = Session {
                id: sid,
                launch: chat::Launch {
                    provider: Provider::Claude,
                    session_id: None,
                    recipe: LaunchRecipe {
                        program: "claude".into(),
                        arguments: Vec::new(),
                        working_directory: repository.clone(),
                        environment: Default::default(),
                        unset_environment: Default::default(),
                    },
                    draft_model: None,
                },
                proof: Some(old_proof.clone()),
                terminal: None,
                owned_codex_listener: None,
                native_continuity: chat::NativeContinuity::RetainedClaudeActor {
                    protocol: chat::NativeContinuity::RETAINED_ACTOR_PROTOCOL,
                },
            };
            registry
                .reserve_agent_launch_for_claim(
                    accepted.agent.id,
                    accepted.run.id,
                    &mut claim,
                    &HostedSession::Chat(session.clone()),
                )
                .unwrap();
            let owner = Record {
                version: 4,
                build: None,
                kind: Kind::Native,
                application: crate::instance::APPLICATION_ID.into(),
                boot: old_proof.boot_id.clone(),
                terminal: sid,
                holder: Process { pid: 50, start: 1 },
                root: Process { pid: 51, start: 2 },
            };
            let actor = uuid::Uuid::new_v4();
            if pending {
                registry
                    .register_pending_native_actor_ownership(
                        actor,
                        &owner,
                        &session,
                        Err("fixture"),
                    )
                    .unwrap();
            } else {
                registry
                    .register_native_actor_ownership(actor, &owner, &session, Err("fixture"))
                    .unwrap();
            }
            (sid, actor)
        };

        let (_dead_sid, dead_actor) = register_launch("pending-dead", true);
        let (occupied_sid, occupied_actor) = register_launch("pending-occupied", true);
        let (_installed_sid, installed_actor) = register_launch("installed", false);

        let shared = Arc::new(crate::host::model::RegistryMutex::new("registry", registry));
        let occupied = BTreeSet::from([occupied_sid]);
        let abandoned = abandoned_pending_launch_actors(&new_proof, &shared, &occupied);

        assert!(abandoned.contains(&dead_actor));
        assert!(!abandoned.contains(&occupied_actor));
        assert!(!abandoned.contains(&installed_actor));
    }
}
