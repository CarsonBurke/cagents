//! Startup loss reconciliation, ended-actor collection, and retired receipt compaction.

use super::*;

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
    let actors = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        state
            .chats
            .values()
            .filter_map(|record| {
                let identity = record.handle().actor_identity()?;
                (identity.instance == record.execution_instance())
                    .then(|| (record.handle(), record.session()))
            })
            .collect::<Vec<_>>()
    };
    let registry = crate::host::agent_execution::registry(host).ok();
    let mut retained = crate::host::model::Retained::default();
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
        for run in handle.retained_runs() {
            retained
                .runs
                .extend(aliases.iter().map(|alias| (run, alias.clone())));
        }
        retained.actors.extend(aliases);
    }
    retained.runs.extend(held_runs(host, registry.as_ref()));
    retained.returning = returning_chats(host);
    retained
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
    for target in actors {
        if let Err(error) = reconcile_startup_loss(host, &registry, &target) {
            tracing::warn!(id = %target.source.id, %error,
                "retained continuity loss is not committed yet; the helper retains it for the outcome broker");
            wake(host, target.source.id);
        }
    }
    Ok(())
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
    let changed = {
        let mut registry = lock_for_owner_check(registry);
        require_execution_owner(&registry, owner, execution, || {
            target.confirmed_projection()
        })?;
        require_published_identity(&registry, identity.instance, required.as_deref())?;
        registry.commit_native_actor_loss(
            identity.instance,
            &identity.record,
            source,
            &loss.affected_runs,
            &loss.reason,
            chat::now_ms().unwrap_or(0),
        )?
    };
    if changed {
        crate::host::agent_execution::announce(host, registry);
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
            let retirement = match Handle::inspect_retained_retirement(ownership.owner(), &proof) {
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
