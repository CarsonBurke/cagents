//! Exact, retryable cleanup when a retained provider cannot attach its history.
use super::*;
use crate::daemon::{
    holder_registry::{self as registry, Kind},
    owned_children::DetachedWork,
};

#[derive(Clone)]
pub(in crate::host) struct NativeClose {
    source: Session,
    /// `source` as its provider has named it since launch, which a closing
    /// pane may name instead.
    named: Session,
    owner: chat::native_holder::Detached,
    closed: bool,
    paired: Option<RetainedPair>,
}

impl NativeClose {
    pub(in crate::host) fn source(&self) -> &Session {
        &self.source
    }

    pub(in crate::host) fn named(&self) -> &Session {
        &self.named
    }

    /// A retained close of `source`'s unpaired owner, as Close records it once
    /// it adopts that owner, and once its Release is answered when `closed`.
    #[cfg(test)]
    pub(in crate::host) fn adopted(
        source: Session,
        owner: chat::native_holder::Detached,
        closed: bool,
    ) -> Self {
        Self {
            named: source.clone(),
            source,
            owner,
            closed,
            paired: None,
        }
    }

    /// This close with its conversation as its provider named it.
    #[cfg(test)]
    pub(in crate::host) fn named_as(mut self, named: Session) -> Self {
        self.named = named;
        self
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn with_pair(
        mut self,
        host: &SharedHost,
        recovery: &chat::native_holder::Recovery,
    ) -> Self {
        self.paired = retained_pair(
            host,
            &recovery.source,
            recovery.source.terminal.as_deref(),
            recovery.paired_holder.as_ref(),
            &self.owner.proof,
        )
        .unwrap();
        assert!(self.paired.is_some());
        self
    }

    pub(in crate::host) fn working_directory(&self) -> &std::path::Path {
        &self.source.launch.recipe.working_directory
    }
}

#[derive(Clone)]
struct RetainedPair {
    // Only a live pair needs a close source. A receipt-proved completed pair
    // still keeps its exact handle for the replacement fences below.
    source: Option<crate::model::TerminalSession>,
    holder: crate::terminal::holder::Record,
    handle: Option<crate::terminal::TerminalHandle>,
    original_role: Option<registry::OriginalRole>,
}

/// Codex cleanup does not require provider history or a successful attach.
/// Claude cleanup adopts its authenticated resident reducer with close-only
/// authority from its durable registration; this grants no account read or input
/// authority. Exact ownership and the current daemon lease authorize either
/// route; disappearance never proves a successful close. A Codex owner that
/// ended without a receipt settles only on the evidence that nothing of it can
/// still run; see `settle_lost_execution`.
pub(in crate::host) fn close_retained(host: &SharedHost, source: &Session) -> Result<(), String> {
    close_retained_inner(host, source, None, None, DetachedWork::Stop)
}

pub(super) fn close_from_pane(host: &SharedHost, source: &Session) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    let detached = DetachedWork::Stop;
    #[cfg(target_os = "macos")]
    let detached = super::super::agent_execution::detached_work_on_close(host, source.id);
    close_retained_inner(host, source, None, None, detached)
}

pub(super) fn close_captured(
    host: &SharedHost,
    source: &Session,
    target: &super::CloseTarget,
    closing: &capacity::Reservation,
    detached: DetachedWork,
) -> Result<(), String> {
    close_retained_inner(host, source, Some(closing), Some(target), detached)
}

fn close_retained_inner(
    host: &SharedHost,
    source: &Session,
    closing: Option<&capacity::Reservation>,
    expected: Option<&super::CloseTarget>,
    detached: DetachedWork,
) -> Result<(), String> {
    let require_exact = detached == DetachedWork::Stop;
    if let Some(expected) = expected {
        expected
            .require_current(host)
            .map_err(|error| error.message)?;
    }
    super::super::agent_execution::preflight_retirement(host, source)?;
    let ended_startup =
        super::retained_actor::settle_ended_startups(host, source, closing.is_some())?;
    if chat::runtime::supports_retained_json_lines(source.launch.provider) {
        if source
            .native_continuity
            .retained_actor_protocol()
            .is_some_and(|protocol| protocol != chat::NativeContinuity::RETAINED_ACTOR_PROTOCOL)
        {
            return Err(
                "This retained actor protocol is unsupported; its owner was preserved".into(),
            );
        }
        let socket = registry::socket(&registry::directory(Kind::Native)?, source.id);
        let owner = registry::recovery_candidate(&socket, Kind::Native)?;
        let hosted = host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .chats
            .get(&source.id)
            .is_some_and(|record| record.handle().actor_identity().is_some());
        if hosted
            || source.native_continuity.retains_provider()
            || owner.as_ref().is_some_and(|record| {
                Handle::is_remote_record(record)
                    || record.build.as_ref().is_some_and(|build| {
                        build
                            .capabilities
                            .iter()
                            .any(|capability| capability.starts_with("claude-actor-"))
                    })
            })
        {
            // An earlier owner of this conversation proves its end instead.
            if let Some(super::retained_actor::ClosedStartup { startup, .. }) = ended_startup {
                super::retained_actor::forget_startup(host, &startup.source, &startup.context);
            }
            return if let Some(expected) = expected {
                super::retained_actor::close_captured(host, source, expected, closing, detached)
            } else {
                super::retained_actor::close_unattached_with(host, source, owner, detached)
            };
        }
    }
    let (proof, pending, actor, named, archived_source) = {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state.shutting_down()
            || if let Some(closing) = closing {
                !closing.holds(&state, source.id)
            } else {
                state.chat_spawning.contains_key(&source.id)
            }
            || state.chat_handoffs.contains_key(&source.id)
        {
            return Err("Native ownership changed or another transition is pending; close the current conversation instead".into());
        }
        if expected.is_some_and(|expected| {
            !state
                .chats
                .get(&source.id)
                .is_some_and(|record| expected.matches(record))
        }) {
            return Err("The exact hosted attachment changed before native cleanup".into());
        }
        let mut archived_source = None;
        let actor = if let Some(record) = state.chats.get(&source.id) {
            // Ordinary close has joined this exact captured attachment and
            // proved its provider teardown. A retained protocol diagnosis must
            // not block its paired cleanup; unattached cleanup still cannot
            // bypass a failed or live actor's own close path.
            let closed_capture = expected.is_some() && record.handle().is_completed();
            if record.handle().owns_work() && !closed_capture {
                return Err("The native actor still owns work; use its existing close path".into());
            }
            // Identity/continuity are cached actor metadata; never hydrate a
            // potentially remote transcript while holding HostState.
            let observed = record.current_session();
            let reserved_current = closing.is_some_and(|closing| {
                closing.holds(&state, source.id)
                    && state
                        .chat_close_reservations
                        .get(&source.id)
                        .is_some_and(|removal| {
                            removal.source == record.session() && removal.current == *source
                        })
            });
            if record.session() != *source
                && observed != *source
                && !reserved_current
                && !state
                    .upgrade_chats
                    .get(&source.id)
                    .is_some_and(|aliases| aliases.iter().any(|alias| alias.source == *source))
            {
                let store = state
                    .upgrade_evidence
                    .get()
                    .ok_or("The completed native actor does not match this exact descriptor")?;
                archived_source = Some((store, observed));
            }
            Some(super::CloseTarget::from_record(record))
        } else {
            None
        };
        let named = state
            .chats
            .get(&source.id)
            .map_or_else(|| source.clone(), |record| record.names(source));
        let pending = state.native_closing.get(&source.id).cloned();
        if pending
            .as_ref()
            .is_some_and(|pending| pending.source != *source)
        {
            return Err("Native cleanup is reserved by a different exact descriptor".into());
        }
        if pending.is_none() && state.native_closing.len() >= 128 {
            return Err(
                "Unconfirmed native cleanup owners reached their capacity; retry their close first"
                    .into(),
            );
        }
        if closing.is_none() {
            state.chat_spawning.insert(source.id, source.clone());
            state.inventory_changed();
        }
        (
            state.proof().clone(),
            pending,
            actor,
            named,
            archived_source,
        )
    };
    let mut local_startup = None;
    let result = (|| {
        if let Some((store, observed)) = archived_source {
            if !store.proves_exact_recovered_source(source, &observed)? {
                return Err(
                    "The completed native actor does not match this exact descriptor".into(),
                );
            }
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            if state.proof() != &proof
                || state.shutting_down()
                || !state.chats.get(&source.id).is_some_and(|record| {
                    actor.as_ref().is_some_and(|actor| actor.matches(record))
                        && record.current_session() == observed
                })
            {
                return Err("The exact hosted attachment changed before native cleanup".into());
            }
        }
        if let Some(actor) = &actor {
            actor.require_current(host).map_err(|error| error.message)?;
            super::super::agent_execution::flush_observations(host, source.id, actor.instance)?;
        }
        local_startup = super::retained_actor::prove_local_startup_closed(host, source, &named)?
            .or(ended_startup);
        let socket = registry::socket(&registry::directory(Kind::Native)?, source.id);
        let mut receipt = match &pending {
            Some(pending) => chat::native_holder::closed_source_for_owner(
                source,
                &proof,
                &pending.owner.record,
                require_exact,
            ),
            None => close_receipt(source, &proof, require_exact),
        }?;
        let owner = match pending
            .as_ref()
            .map(|pending| pending.owner.record.clone())
            .or_else(|| receipt.as_ref().map(|(record, _)| record.clone()))
        {
            Some(owner) => owner,
            None => match registry::recovery_candidate(&socket, Kind::Native)? {
                Some(record) if !chat::native_holder::retire_abandoned(&record)? => record,
                // The owner ended without a receipt and left nothing to
                // adopt. The resident, if any, is removed below.
                _ => {
                    return super::settle_lost_execution_after_startup(
                        host,
                        source,
                        &proof,
                        local_startup.as_ref(),
                    );
                }
            },
        };
        let read_owned_receipt =
            || chat::native_holder::closed_source_for_owner(source, &proof, &owner, require_exact);
        // A retry may have no live holder left to authenticate the current
        // agent descriptors. In that case retirement uses allocation-wide
        // absence evidence, while the pair still uses its captured identity.
        let abandoned = if let Some(pending) = &pending
            && receipt.is_none()
            && !owner.holder.is_current()
        {
            if !pending.owner.retire_exited()? {
                return Err(super::lost_execution_refusal(source, super::Holds::Running));
            }
            true
        } else {
            false
        };
        if abandoned {
            // Publication precedes discovery retirement. An exited holder may
            // have left a receipt that only became usable after retirement.
            receipt = read_owned_receipt()?;
        }
        // A holder that died while its provider runs on can no longer be
        // asked to stop it, and nothing else may: say so, rather than fail
        // reaching the holder. Linux receipts do not distinguish Stop from
        // Spare, so an unfinished pair still needs the survivor check there.
        let check_survivors =
            receipt.is_none() || cfg!(target_os = "linux") && matches!(&receipt, Some((_, false)));
        if check_survivors
            && !abandoned
            && let Some(refusal) = super::holder_lost_refusal(source, &owner)?
        {
            return Err(refusal);
        }
        if !abandoned || receipt.is_some() {
            preflight_current_retirements(host, source, &owner, &proof)?;
        }
        if let Some((record, true)) = &receipt {
            debug_assert_eq!(*record, owner);
            retire_closed_execution(host, source, &owner, &proof, require_exact)?;
            return Ok(());
        }
        let mut pending = match pending {
            Some(pending) => pending,
            None if receipt.is_some() => {
                let (record, _) = receipt.as_ref().unwrap();
                let pending = NativeClose {
                    source: source.clone(),
                    named: named.clone(),
                    owner: chat::native_holder::Detached::from_receipt(
                        record.clone(), source.clone(), proof.clone(), require_exact,
                    )?,
                    closed: true,
                    paired: retained_pair(
                        host,
                        source,
                        source.terminal.as_deref(),
                        Some(&chat::native_holder::closed_pair_holder(source, &proof, record, require_exact)?.ok_or("The native cleanup receipt lacks its original paired holder identity")?),
                        &proof,
                    )?,
                };
                host.lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .native_closing
                    .insert(source.id, pending.clone());
                pending
            }
            None => {
                let (recovery, _) = chat::native_holder::inspect_sources(
                    &owner,
                    &proof,
                    std::slice::from_ref(source),
                )?;
                if !recovery.recognizes(source) {
                    return Err(
                        "Native holder does not recognize this exact issued descriptor".into(),
                    );
                }
                let paired = retained_pair(
                    host,
                    &recovery.source,
                    recovery.source.terminal.as_deref(),
                    recovery.paired_holder.as_ref(),
                    &proof,
                )?;
                let holder = chat::native_holder::adopt_for_close(&owner, source, &proof)?;
                let pending = NativeClose {
                    source: source.clone(),
                    named: named.clone(),
                    owner: holder.preserve(),
                    closed: false,
                    paired,
                };
                host.lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .native_closing
                    .insert(source.id, pending.clone());
                pending
            }
        };
        if let Some(pair) = &pending.paired {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            if state
                .terminals
                .get(&pair.holder.terminal)
                .is_some_and(|current| {
                    pair.handle
                        .as_ref()
                        .is_none_or(|expected| !current.handle.same_worker(expected))
                })
            {
                return Err(
                    "The paired terminal was replaced; its replacement was not stopped".into(),
                );
            }
        }
        if let Some(expected) = expected {
            expected
                .require_current(host)
                .map_err(|error| error.message)?;
        }
        if !pending.closed && !abandoned && receipt.is_none() {
            #[cfg(target_os = "linux")]
            pending.owner.close_retaining_receipt()?;
            #[cfg(target_os = "macos")]
            pending.owner.close_retaining_receipt_with(detached)?;
            pending.closed = true;
            host.lock()
                .unwrap_or_else(|p| p.into_inner())
                .native_closing
                .insert(source.id, pending.clone());
        }
        if let Some(expected) = expected {
            expected
                .require_current(host)
                .map_err(|error| error.message)?;
        }
        let mut has_receipt = (!abandoned || receipt.is_some()) && read_owned_receipt()?.is_some();
        if !has_receipt && !abandoned {
            if !pending.owner.retire_exited()? {
                return Err("The native cleanup receipt is unavailable and the original holder's exit is unconfirmed".into());
            }
            has_receipt = read_owned_receipt()?.is_some();
        }
        if !has_receipt {
            if registry::recovery_candidate(&socket, Kind::Native)?.is_some() {
                return Err(
                    "A native holder still claims this conversation. Its close remains pending."
                        .into(),
                );
            }
            super::refuse_scheduled_agent(host, source)?;
        }
        if let Some(pair) = &pending.paired {
            if let Some(source) = &pair.source {
                let handle = pair.handle.as_ref().expect("captured worker source");
                handle.close_with_receipt(source, &proof)?;
            } else if !crate::terminal::holder::cleanup::confirmed_owner_with_role(
                &pair.holder,
                &proof,
                pair.original_role.as_ref(),
            )? {
                return Err(
                    "Paired terminal teardown is not proved; its ownership was retained".into(),
                );
            }
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            if state
                .terminals
                .get(&pair.holder.terminal)
                .is_some_and(|current| {
                    pair.handle
                        .as_ref()
                        .is_none_or(|handle| !current.handle.same_worker(handle))
                })
            {
                return Err(
                    "The paired terminal changed during cleanup; its replacement was retained"
                        .into(),
                );
            }
            state.retire_terminal(pair.holder.terminal);
        }
        if !has_receipt {
            // The paired holder has its own close proof. It must be gone
            // before the lost-execution check scans for remaining writers.
            return super::settle_lost_execution_after_startup(
                host,
                source,
                &proof,
                local_startup.as_ref(),
            );
        }
        chat::native_holder::confirm_pair_closed(
            source,
            &proof,
            &pending.owner.record,
            require_exact,
        )?;
        // Keep the proved owner while durable retirement is retryable. An SQL
        // failure cannot force a second Release or lose its cleanup evidence.
        retire_closed_execution(host, source, &pending.owner.record, &proof, require_exact)?;
        Ok(())
    })();
    // An unattached close can also retire a reader of saved history. It
    // owns no provider but still pages and publishes. Join it while the
    // reservation is held, outside HostState. On error release the same
    // reservation below and keep the record for another attempt.
    let result = result.and_then(|()| {
        if let Some(actor) = &actor
            && actor.handle.is_read_only_history()
        {
            actor.handle.close()?;
        }
        Ok(())
    });
    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
    if closing.is_some_and(|closing| !closing.holds(&state, source.id)) {
        return Err("Native close reservation changed; replacement ownership was retained".into());
    }
    if closing.is_none() {
        state.chat_spawning.remove(&source.id);
        state.inventory_changed();
    }
    if result.is_ok() {
        if expected.is_some_and(|expected| {
            !state
                .chats
                .get(&source.id)
                .is_some_and(|record| expected.matches(record))
        }) {
            return Err("The exact hosted attachment changed during native cleanup; replacement was preserved".into());
        }
        let mut retired = None;
        if let Some(actor) = &actor {
            if state.chats.get(&source.id).is_some_and(|record| {
                record.execution_instance() != actor.instance
                    || !record.handle().same_actor(&actor.handle)
            }) {
                return Err(
                    "The native actor was replaced during cleanup; its replacement was retained"
                        .into(),
                );
            }
            retired = state.remove_chat(source.id);
        }
        state.native_closing.remove(&source.id);
        state.settle_native_adoption(source.id);
        if let Some(notifications) = state.services.notifications() {
            notifications.retire(source.id);
        }
        drop(state);
        drop(retired);
        if let Some(super::retained_actor::ClosedStartup { startup, .. }) = local_startup {
            super::retained_actor::forget_startup(host, &startup.source, &startup.context);
        }
        super::super::state::retire_unattached_upgrade_chat(host, source.id);
        super::super::state::retire_recovered_upgrade_chat(host, source.id);
    }
    result
}

/// The caller may be an authenticated old alias, while the agent already
/// retains the adopted descriptor. Authenticate and preflight the same CURRENT
/// source set that retirement will use, before adoption or Release changes it.
fn preflight_current_retirements(
    host: &SharedHost,
    caller: &Session,
    owner: &registry::Record,
    proof: &HostSessionProof,
) -> Result<(), String> {
    let Ok(store) = super::super::agent_execution::registry(host) else {
        return Ok(());
    };
    let sources = store
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .retained_agent_sources(caller.id)?;
    if sources.is_empty() {
        return Ok(());
    }
    let mut requested = vec![caller.clone()];
    for retained in &sources {
        let crate::agent_execution::HostedSession::Chat(current) = retained else {
            return Err("Retained execution ownership changed to another surface".into());
        };
        let recognized_receipt =
            chat::native_holder::closed_source_for_owner(current, proof, owner, false)?.is_some();
        if !recognized_receipt {
            requested.push(current.clone());
        }
    }
    if requested.len() > 1 {
        let (recovery, _) = chat::native_holder::inspect_sources(owner, proof, &requested)?;
        if !recovery.recognizes(caller) {
            return Err("Native holder does not recognize this exact issued descriptor".into());
        }
        if requested[1..]
            .iter()
            .any(|current| !recovery.recognizes(current))
        {
            return Err("The current execution descriptor is not covered by this exact native holder lineage; no teardown was requested".into());
        }
    }
    let mut store = store.lock().unwrap_or_else(|p| p.into_inner());
    for retained in &sources {
        store.preflight_agent_retirement(retained)?;
    }
    Ok(())
}

fn close_receipt(
    source: &Session,
    proof: &HostSessionProof,
    require_exact: bool,
) -> Result<Option<(registry::Record, bool)>, String> {
    if require_exact {
        chat::native_holder::closed_source_for_stop(source, proof)
    } else {
        chat::native_holder::closed_source(source, proof)
    }
}

fn retire_closed_execution(
    host: &SharedHost,
    source: &Session,
    owner: &registry::Record,
    proof: &HostSessionProof,
    require_exact: bool,
) -> Result<(), String> {
    let Ok(registry) = super::super::agent_execution::registry(host) else {
        return Ok(());
    };
    let sources = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .retained_agent_sources(source.id)?;
    let mut verified = Vec::new();
    for source in sources {
        let crate::agent_execution::HostedSession::Chat(source) = source else {
            return Err("Retained execution ownership changed to another surface".into());
        };
        if !chat::native_holder::closed_source_for_owner(&source, proof, owner, require_exact)?
            .is_some_and(|(_, paired_closed)| paired_closed)
        {
            return Err("The current execution descriptor is not covered by this exact native teardown receipt".into());
        }
        verified.push(source);
    }
    for source in verified {
        super::super::agent_execution::retired(host, &source)?;
    }
    Ok(())
}

fn retained_pair(
    host: &SharedHost,
    native_source: &Session,
    terminal: Option<&crate::model::TerminalSession>,
    holder: Option<&crate::terminal::holder::Record>,
    proof: &HostSessionProof,
) -> Result<Option<RetainedPair>, String> {
    if terminal.is_none() && holder.is_none() {
        return Ok(None);
    }
    let holder = holder.ok_or("This older paired native holder has no exact terminal-owner evidence; automatic paired cleanup was refused")?;
    if terminal.is_some_and(|terminal| terminal.id != holder.terminal) {
        return Err("The paired source differs from its authenticated holder identity".into());
    }
    // The caller has already matched this native source against the live
    // holder's full recovery or its exact durable source-digest receipt.
    let original_role = registry::OriginalRole::authenticated(
        holder,
        native_source
            .proof
            .as_ref()
            .ok_or("Paired native source has no proof")?,
        proof,
    )?;
    let state = host.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(current) = state.terminals.get(&holder.terminal) {
        if current.handle.holder_identity() != Some(holder) {
            return Err(
                "The original paired terminal holder was replaced; its replacement was not stopped"
                    .into(),
            );
        }
        if state.proof() != proof || !proof.is_complete() {
            return Err("The paired terminal belongs to a different daemon owner".into());
        }
        let handle = current.handle.clone();
        if handle.is_completed() {
            // A completed worker has no live projection. Its exact holder's
            // source-digest receipt can recognize the acknowledged source even
            // when the observer descriptor and old aliases no longer show it.
            // Keep this same worker for the later replacement fences.
            drop(state);
            let confirmed = match terminal {
                Some(terminal) => crate::terminal::holder::cleanup::confirmed_with_role(
                    terminal,
                    holder,
                    proof,
                    original_role.as_ref(),
                )?,
                None => crate::terminal::holder::cleanup::confirmed_owner_with_role(
                    holder,
                    proof,
                    original_role.as_ref(),
                )?,
            };
            if !confirmed {
                return Err(
                    "The completed paired terminal has not proved its exact teardown".into(),
                );
            }
            return Ok(Some(RetainedPair {
                source: None,
                holder: holder.clone(),
                handle: Some(handle),
                original_role,
            }));
        }
        // Cleanup owns the authenticated worker, not observer 0's attachment.
        // A live projection failure must refuse, never use a presentation or
        // historical descriptor as a substitute ownership proof.
        let projected = state.native_terminal_projection(holder.terminal)?;
        if projected.continuity.live_proof().as_ref() != Some(proof) {
            return Err("The paired terminal belongs to a different daemon owner".into());
        }
        let descriptor = state
            .descriptor_with_lineage(0, holder.terminal)
            .map_err(|error| error.message)?;
        if terminal.is_some_and(|terminal| {
            projected != *terminal
                && descriptor.session != *terminal
                && !descriptor.upgrade_sources.contains(terminal)
        }) {
            return Err(
                "The paired terminal does not retain this exact native holder's source identity"
                    .into(),
            );
        }
        return Ok(Some(RetainedPair {
            source: Some(projected),
            holder: holder.clone(),
            handle: Some(handle),
            original_role,
        }));
    }
    drop(state);
    // The native holder's authenticated recovery/receipt owns this exact
    // terminal incarnation, even when the caller predates pair publication.
    if !crate::terminal::holder::cleanup::confirmed_owner_with_role(
        holder,
        proof,
        original_role.as_ref(),
    )? {
        return Err(
            "The original paired terminal is unavailable and its teardown is not proved".into(),
        );
    }
    Ok(Some(RetainedPair {
        source: None,
        holder: holder.clone(),
        handle: None,
        original_role,
    }))
}
