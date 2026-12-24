//! Retained-actor startup registration, exit settlement, and cleanup reconciliation.

use super::*;

#[derive(Clone)]
pub(in crate::host) struct Startup {
    pub(in crate::host::chat) source: Session,
    pub(in crate::host::chat) requested: Session,
    pub(in crate::host::chat) context: Arc<chat::protocol::ExecutionContext>,
    /// A failed in-process startup needs teardown before any holder adoption.
    pub(in crate::host::chat) local: bool,
    /// Its transport launches a Codex app-server on the pane's own listener.
    pub(in crate::host::chat) owned_codex: Option<OwnedCodexStartup>,
    /// An initial named resume failed after installation. Only this exact
    /// attachment may finish its normal semantic close before a retry starts.
    pub(in crate::host::chat) failed_close: Option<crate::host::chat::CloseTarget>,
}

#[derive(Clone)]
pub(in crate::host::chat) struct OwnedCodexStartup {
    /// The thread lock in the effective account home selected at launch.
    pub(in crate::host::chat) writer_lock: Option<std::path::PathBuf>,
}

pub(in crate::host::chat) struct ClosedStartup {
    pub(in crate::host::chat) startup: Startup,
    pub(in crate::host::chat) outcome: chat::protocol::LaunchOutcome,
}

impl Startup {
    pub(in crate::host) fn working_directory(&self) -> &std::path::Path {
        &self.source.launch.recipe.working_directory
    }

    pub(in crate::host) fn local_source(&self) -> Option<&Session> {
        self.local.then_some(&self.source)
    }

    pub(in crate::host::chat) fn matches(&self, source: &Session) -> bool {
        &self.source == source || &self.requested == source
    }

    pub(in crate::host::chat) fn same_launch(&self, other: &Self) -> bool {
        self.source == other.source && Arc::ptr_eq(&self.context, &other.context)
    }

    pub(in crate::host) fn matches_owner(
        &self,
        source: &Session,
        context: &Arc<chat::protocol::ExecutionContext>,
    ) -> bool {
        &self.source == source && Arc::ptr_eq(&self.context, context)
    }

    pub(super) fn owns_exit(&self, state: &HostState) -> bool {
        !self.local
            && state.ordinary_exit_cleanup_pending()
            && state
                .native_actor_startups
                .get(&self.source.id)
                .is_some_and(|current| current.matches_owner(&self.source, &self.context))
    }
}

pub(in crate::host::chat) fn local_startup_conflicts(
    state: &HostState,
    source: &Session,
    retrying: Option<&Startup>,
) -> bool {
    state.native_actor_startups.values().any(|pending| {
        pending.local
            && (pending.source.id == source.id
                || same_conversation(&pending.source.launch, &source.launch))
            && retrying.is_none_or(|retrying| !pending.same_launch(retrying))
    })
}

pub(in crate::host) fn cancel_startups_for_exit(state: &HostState) {
    for pending in state
        .native_actor_startups
        .values()
        .filter(|pending| !pending.local)
    {
        pending.context.request_startup_cancel();
    }
}

#[cfg(all(test, target_os = "linux"))]
pub(in crate::host) mod startup_install_fixture {
    use crate::host::chat::TerminalId;
    use std::sync::{Mutex, mpsc};

    type Gate = (Option<TerminalId>, mpsc::SyncSender<()>, mpsc::Receiver<()>);
    static PAUSE: Mutex<Option<Gate>> = Mutex::new(None);

    pub(in crate::host) fn arm(id: TerminalId) -> (mpsc::Receiver<()>, mpsc::SyncSender<()>) {
        arm_for(Some(id))
    }

    /// Pauses the next startup, whatever ID it gets.
    pub(in crate::host) fn arm_next() -> (mpsc::Receiver<()>, mpsc::SyncSender<()>) {
        arm_for(None)
    }

    fn arm_for(id: Option<TerminalId>) -> (mpsc::Receiver<()>, mpsc::SyncSender<()>) {
        let (arrived, waiting) = mpsc::sync_channel(1);
        let (release, resumed) = mpsc::sync_channel(1);
        let mut pause = PAUSE.lock().unwrap();
        assert!(pause.is_none());
        *pause = Some((id, arrived, resumed));
        (waiting, release)
    }

    pub(in crate::host::chat) fn pause_before_commit(id: TerminalId) {
        let mut pause = PAUSE.lock().unwrap();
        if pause
            .as_ref()
            .is_some_and(|(expected, _, _)| expected.is_none_or(|expected| expected == id))
        {
            let (_, arrived, resumed) = pause.take().unwrap();
            drop(pause);
            arrived.send(()).unwrap();
            resumed
                .recv_timeout(crate::test_timing::EVENTUALLY)
                .unwrap();
        }
    }
}

/// A retained helper has its own sole waiter rather than an exit-drain
/// ticket. Leave its exact registration in place until that waiter proves
/// teardown or the installed host record takes custody.
pub(in crate::host) fn startups_settled_for_exit(state: &HostState) -> bool {
    state
        .native_actor_startups
        .values()
        .all(|pending| pending.local)
}

/// Runs outside the accept loop after the admitted readers have returned.
/// Keep an installed actor on the semantic path across retries, including
/// when its helper reaps before the last Registry write succeeds.
pub(in crate::host) fn settle_startups_for_exit(host: &SharedHost) {
    let mut pending = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        state
            .native_actor_startups
            .values()
            .filter(|startup| !startup.local)
            .cloned()
            .map(|startup| (startup, ExitStartup::Waiting))
            .collect::<Vec<_>>()
    };
    let mut wait = Duration::from_millis(25);
    while !pending.is_empty() {
        pending.retain_mut(|(startup, phase)| {
            match settle_startup_for_exit(host, startup, phase) {
                Ok(settled) => !settled,
                Err(error) => {
                    tracing::warn!(%error, "Retaining original native startup during daemon exit");
                    true
                }
            }
        });
        if !pending.is_empty() {
            thread::sleep(wait);
            wait = (wait * 2).min(Duration::from_secs(2));
        }
    }
}

pub(super) enum ExitStartup {
    Waiting,
    Semantic(Box<(chat::runtime::ActorIdentity, Session)>),
    Retired,
}

pub(super) fn settle_startup_for_exit(
    host: &SharedHost,
    startup: &Startup,
    phase: &mut ExitStartup,
) -> Result<bool, String> {
    let (proof, managed) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if !startup.owns_exit(&state) {
            return Ok(true);
        }
        if state.chat_spawning.contains_key(&startup.requested.id)
            || state.chat_spawning.contains_key(&startup.source.id)
        {
            return Ok(false);
        }
        let managed = state
            .execution_startups
            .find_map(|(agent, (source, context))| {
                (Arc::ptr_eq(context, &startup.context) && source.id() == startup.requested.id)
                    .then(|| (*agent, source.clone()))
            });
        (state.proof().clone(), managed)
    };

    startup.context.request_startup_cancel();
    if matches!(phase, ExitStartup::Waiting)
        && settle_killed_startup(host, &startup.context)? != KilledStartup::Unsettled
    {
        // The next daemon settles the chat of one that was installed.
        *phase = ExitStartup::Retired;
    }
    if matches!(phase, ExitStartup::Waiting)
        && let Some(identity) = startup.context.retained_startup_identity()
        && !clear_uninstalled_startup(host, &startup.context)?
    {
        let committed = startup.context.startup_needs_semantic_cleanup();
        let Some(source) = installed_source_for_exit(host, startup, &identity, &proof, committed)?
        else {
            return Ok(false);
        };
        *phase = ExitStartup::Semantic(Box::new((identity, source)));
    }
    if let ExitStartup::Semantic(target) = phase {
        let (identity, source) = target.as_ref();
        close_with_target_inner(
            host,
            source,
            Some(identity.record.clone()),
            CloseAuthority::Shutdown(startup, identity),
            None,
            Ending::Stopped,
            crate::host::agent_execution::detached_work_on_startup_close(
                host,
                source.id,
                managed.as_ref(),
            ),
        )?;
        *phase = ExitStartup::Retired;
    }
    let settled = if matches!(phase, ExitStartup::Retired) {
        startup.context.startup_reaped()
    } else {
        startup.context.settle_cancelled_startup(false)
    };
    if !settled {
        return Ok(false);
    }
    if let Some((agent, source)) = &managed {
        crate::host::agent_execution::registry(host)?
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear_quiescent_agent_launch(*agent, source)?;
    }
    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
    if startup.owns_exit(&state) {
        if let Some((agent, _)) = managed {
            state.execution_startups.remove(&agent);
        }
        state.native_actor_startups.remove(&startup.source.id);
        state.inventory_changed();
    }
    Ok(true)
}

pub(super) fn clear_uninstalled_startup(
    host: &SharedHost,
    context: &chat::protocol::ExecutionContext,
) -> Result<bool, String> {
    if !context.startup_ended_uninstalled() {
        return Ok(false);
    }
    let Some(source) = context.startup_census_source() else {
        return Ok(true);
    };
    let identity = context
        .retained_startup_identity()
        .ok_or("Retained startup exit lost its exact helper identity")?;
    crate::host::agent_execution::registry(host)?
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .forget_uninstalled_native_actor(&identity, &source)?;
    Ok(true)
}

/// What is left of a startup whose helper was killed.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum KilledStartup {
    /// It wasn't killed, or something of it still runs.
    Unsettled,
    /// Nothing of it runs, and nothing was ever sent to it.
    Uninstalled,
    /// Nothing of it runs. It was installed, so its chat settles as any chat
    /// whose helper died does.
    Installed,
}

/// Settles a startup whose helper was killed. Nothing more will report how it
/// ended, so without this it would hold its conversation until the daemon
/// ends. A helper's census entry is pending until its installation is
/// recorded, which precedes any input, so once neither it nor its provider
/// runs a pending entry has nothing to retire.
///
/// The caller holds the conversation's reservation, or its daemon is exiting.
pub(super) fn settle_killed_startup(
    host: &SharedHost,
    context: &chat::protocol::ExecutionContext,
) -> Result<KilledStartup, String> {
    if !context.startup_killed() {
        return Ok(KilledStartup::Unsettled);
    }
    let Some(identity) = context.retained_startup_identity() else {
        return Ok(KilledStartup::Unsettled);
    };
    let proof = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .proof()
        .clone();
    if !Handle::inspect_abandoned_actor(&identity.record, &proof)? {
        return Ok(KilledStartup::Unsettled);
    }
    let registry = crate::host::agent_execution::registry(host)?;
    let mut registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    let Some(ownership) = registry.native_actor_ownership(identity.instance)? else {
        return Ok(KilledStartup::Uninstalled);
    };
    if !ownership.is_pending() {
        return Ok(KilledStartup::Installed);
    }
    let source = ownership.source().clone();
    registry.forget_uninstalled_native_actor(&identity, &source)?;
    Ok(KilledStartup::Uninstalled)
}

/// Releases a conversation from starts whose helper ended or was killed before
/// its installation, for a Resume or a Close of it. Each start of a resumed
/// conversation has an ID of its own, so they are found by the conversation
/// too. One that is still changing hands settles itself.
///
/// `reserved`: the caller already holds the reservation of `source`.
pub(in crate::host) fn release_ended_startups(
    host: &SharedHost,
    source: &Session,
    reserved: bool,
) -> Result<(), String> {
    let starts: Vec<_> = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        state
            .native_actor_startups
            .iter()
            .filter(|(id, pending)| {
                !pending.local
                    && pending.failed_close.is_none()
                    && !state.chats.contains_key(id)
                    && (**id == source.id
                        || same_conversation(&pending.source.launch, &source.launch))
            })
            .map(|(_, pending)| pending.clone())
            .collect()
    };
    for pending in starts {
        let id = pending.source.id;
        let _claim = if reserved && id == source.id {
            None
        } else {
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            if state.chat_spawning.contains_key(&id) || state.chats.contains_key(&id) {
                continue;
            }
            Some(
                super::super::capacity::Reservation::closing(host, &mut state, &pending.source)
                    .map_err(|error| error.message)?,
            )
        };
        if settle_killed_startup(host, &pending.context)? == KilledStartup::Uninstalled
            || clear_uninstalled_startup(host, &pending.context)?
        {
            forget_startup(host, &pending.source, &pending.context);
        }
    }
    Ok(())
}

pub(in crate::host) fn reconcile_startup_cleanup(
    host: &SharedHost,
    context: &chat::protocol::ExecutionContext,
) -> Result<chat::protocol::LaunchOutcome, String> {
    let outcome = match context.reconcile_cleanup() {
        Ok(outcome) => outcome,
        Err(error) => {
            return match settle_killed_startup(host, context)? {
                KilledStartup::Uninstalled => Ok(chat::protocol::LaunchOutcome::TeardownProved),
                KilledStartup::Unsettled | KilledStartup::Installed => Err(error),
            };
        }
    };
    clear_uninstalled_startup(host, context)?;
    Ok(outcome)
}

pub(super) fn installed_source_for_exit(
    host: &SharedHost,
    startup: &Startup,
    identity: &chat::runtime::ActorIdentity,
    proof: &HostSessionProof,
    committed: bool,
) -> Result<Option<Session>, String> {
    let (source, lineage) = match Handle::inspect_remote(&identity.record, proof.clone()) {
        Ok(observation) if &observation.identity == identity && observation.state.installed => {
            (observation.source, observation.previous_sources)
        }
        Ok(observation) if &observation.identity == identity && !committed => return Ok(None),
        Ok(_) => return Err("Native shutdown cleanup lost its original retained actor".into()),
        Err(_) if !committed && !startup.context.startup_reaped() => {
            // A still-private helper can leave on EOF while we inspect it.
            return Ok(None);
        }
        Err(error) => match Handle::inspect_retained_retirement(&identity.record, proof)? {
            RetirementInspection::Verified(retired) if &retired.receipt().identity == identity => (
                retired.receipt().source.clone(),
                retired.receipt().previous_sources.clone(),
            ),
            _ => return Err(error),
        },
    };
    if source != startup.source && !lineage.contains(&startup.source) {
        return Err("Native shutdown cleanup lost its original retained source".into());
    }
    let state = host.lock().unwrap_or_else(|p| p.into_inner());
    // A named start may have published its record before confirmation. Its
    // record is already authenticated for the semantic cleanup path.
    let source = state
        .chats
        .get(&source.id)
        .filter(|record| record.handle().actor_identity().as_ref() == Some(identity))
        .map_or(source, |record| record.session());
    Ok(Some(source))
}
