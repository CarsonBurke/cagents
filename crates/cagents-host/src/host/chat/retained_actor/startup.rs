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
    #[cfg(all(test, target_os = "linux"))]
    pub(in crate::host) fn for_test(
        source: Session,
        context: Arc<chat::protocol::ExecutionContext>,
    ) -> Self {
        Self {
            requested: source.clone(),
            source,
            context,
            local: false,
            owned_codex: None,
            failed_close: None,
        }
    }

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

/// The helper and provider of every start of this conversation whose helper
/// was killed. One killed before it named its provider stands for both, since
/// its provider runs in its session.
pub(in crate::host::chat) fn killed_startup_owners(
    state: &HostState,
    source: &Session,
) -> Vec<(
    crate::daemon::holder_registry::Process,
    crate::daemon::holder_registry::Process,
)> {
    state
        .native_actor_startups
        .values()
        .filter(|pending| {
            pending.source.id == source.id
                || pending.requested.id == source.id
                || same_conversation(&pending.source.launch, &source.launch)
        })
        .filter_map(|pending| {
            let helper = pending.context.killed_startup()?.helper?;
            let root = pending
                .context
                .retained_startup_identity()
                .map_or_else(|| helper.clone(), |identity| identity.record.root);
            Some((helper, root))
        })
        .collect()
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

/// Ends a retained helper created by a refused start and removes its pending
/// census row once teardown is proved. Shutdown-owned, killed, or already
/// committed startups stay with their own custody paths.
pub(in crate::host::chat) fn cleanup_refused_start(
    host: &SharedHost,
    source: &Session,
    context: &Arc<chat::protocol::ExecutionContext>,
) {
    let shutting_down = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .shutting_down();
    if shutting_down
        || context.startup_cancel_requested()
        || context.startup_needs_semantic_cleanup()
    {
        return;
    }
    match context.reconcile_cleanup() {
        Ok(chat::protocol::LaunchOutcome::NoProvider) => {
            forget_startup(host, source, context);
        }
        Ok(chat::protocol::LaunchOutcome::TeardownProved) => {
            match clear_uninstalled_startup(host, context) {
                Ok(true) => forget_startup(host, source, context),
                Ok(false) if context.startup_census_source().is_none() => {
                    forget_startup(host, source, context);
                }
                Ok(false) => {
                    tracing::warn!(
                        chat = %source.id,
                        "Refused retained start proved teardown, but its pending row stayed on disk"
                    );
                }
                Err(error) => {
                    tracing::warn!(
                        chat = %source.id,
                        %error,
                        "Refused retained start proved teardown, but its pending row was not removed"
                    );
                }
            }
        }
        Ok(chat::protocol::LaunchOutcome::Uncertain) => {
            tracing::warn!(
                chat = %source.id,
                "Refused retained start could not confirm helper teardown; ownership remains retained"
            );
        }
        Err(error) => {
            tracing::warn!(
                chat = %source.id,
                %error,
                "Refused retained start could not settle its helper; ownership remains retained"
            );
        }
    }
}

/// Closes and retires an installed helper whose start was refused before host
/// publication (outside daemon shutdown), then releases its startup record once
/// reaped.
pub(in crate::host::chat) fn retire_refused_installed_start(
    host: &SharedHost,
    handle: &Handle,
    startup_source: &Session,
    published_source: &Session,
    context: &Arc<chat::protocol::ExecutionContext>,
) {
    if let Err(error) = handle.close() {
        tracing::warn!(
            chat = %startup_source.id,
            %error,
            "Refused installed start could not close its helper; ownership remains retained"
        );
        return;
    }
    if let Err(error) = publish_retirement(host, handle, published_source) {
        tracing::warn!(
            chat = %startup_source.id,
            %error,
            "Refused installed start closed its helper, but retirement was not published"
        );
        return;
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while !context.startup_reaped() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    if context.startup_reaped() {
        forget_startup(host, startup_source, context);
    }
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
            .map(|startup| (startup, ExitStartup::Waiting, None::<String>))
            .collect::<Vec<_>>()
    };
    let mut wait = Duration::from_millis(25);
    while !pending.is_empty() {
        host.lifecycle()
            .set_shutdown_waiting(Some(describe_pending_startups(&pending)));
        pending.retain_mut(|(startup, phase, last_error)| {
            match settle_startup_for_exit(host, startup, phase) {
                Ok(settled) => {
                    *last_error = None;
                    !settled
                }
                Err(error) => {
                    tracing::warn!(%error, "Retaining original native startup during daemon exit");
                    *last_error = Some(error);
                    true
                }
            }
        });
        if !pending.is_empty() {
            host.lifecycle()
                .set_shutdown_waiting(Some(describe_pending_startups(&pending)));
            thread::sleep(wait);
            wait = (wait * 2).min(Duration::from_secs(2));
        }
    }
    host.lifecycle().set_shutdown_waiting(None);
}

fn describe_pending_startups(pending: &[(Startup, ExitStartup, Option<String>)]) -> String {
    const MAX_ERROR_BYTES: usize = 200;
    let format_one = |(startup, _, error): &(Startup, ExitStartup, Option<String>)| {
        let provider = startup.source.launch.provider.label();
        let id = startup.source.id;
        match error {
            Some(error) => {
                let end = error.floor_char_boundary(MAX_ERROR_BYTES);
                let detail = &error[..end];
                format!("pending {provider} helper {id} ({detail})")
            }
            None => format!("pending {provider} helper {id} to exit"),
        }
    };
    match pending {
        [single] => format_one(single),
        [first, rest @ ..] => {
            format!(
                "{} pending helpers (e.g. {})",
                rest.len() + 1,
                format_one(first)
            )
        }
        [] => "pending helpers".into(),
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
        && matches!(
            settle_killed_startup(host, &startup.context)?,
            KilledStartup::Uninstalled | KilledStartup::Installed
        )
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

/// What a startup whose helper may have been killed still holds.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum KilledStartup {
    /// Its helper wasn't killed, so it settles as it reports.
    Reports,
    /// Its helper was killed, and something of it may still run.
    Running,
    /// Nothing of it runs, and nothing was ever sent to it.
    Uninstalled,
    /// Nothing of it runs. It was installed, so its conversation settles as
    /// any whose helper died does.
    Installed,
}

/// Settles a startup whose helper was killed. Nothing more will report how it
/// ended, so without this it would hold its conversation until the daemon
/// ends. A helper's census entry is pending until its installation is
/// recorded, which precedes any input, so once neither it nor its provider
/// runs a pending entry has nothing to retire. The entry is written after the
/// helper's first answer, and one killed before that has none.
///
/// The caller holds the conversation's reservation, or its daemon is exiting.
pub(super) fn settle_killed_startup(
    host: &SharedHost,
    context: &chat::protocol::ExecutionContext,
) -> Result<KilledStartup, String> {
    use crate::daemon::holder_registry::{self as holders, Kind};
    let Some(killed) = context.killed_startup() else {
        return Ok(KilledStartup::Reports);
    };
    let identity = context.retained_startup_identity();
    let socket = holders::socket(&holders::directory(Kind::Native)?, killed.terminal);
    // One killed before its first answer may already have written its record,
    // which then names its provider as well.
    let record = match (&identity, &killed.helper) {
        (Some(identity), _) => Some(identity.record.clone()),
        (None, Some(helper)) => holders::recovery_candidate(&socket, Kind::Native)?
            .filter(|record| record.holder == *helper),
        (None, None) => return Ok(KilledStartup::Running),
    };
    let ended = match (&record, &killed.helper) {
        (Some(record), _) => chat::runtime::retained_actor_abandoned(&record.holder, &record.root)?,
        (None, Some(helper)) => chat::runtime::retained_actor_abandoned(helper, helper)?,
        (None, None) => false,
    };
    if !ended {
        return Ok(KilledStartup::Running);
    }
    if let Some(identity) = identity {
        let registry = crate::host::agent_execution::registry(host)?;
        let mut registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(ownership) = registry.native_actor_ownership(identity.instance)? {
            if !ownership.is_pending() {
                return Ok(KilledStartup::Installed);
            }
            registry.forget_uninstalled_native_actor(&identity, ownership.source())?;
        }
    }
    // Its record would otherwise read as an owner to reconnect to.
    if let Some(record) = record {
        chat::native_holder::retire_abandoned(&record)?;
    } else if holders::recovery_candidate(&socket, Kind::Native)?.is_none() {
        // It binds its socket before it writes its record, and the next
        // helper of this ID would find the address in use.
        match std::fs::remove_file(&socket) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(format!("Cannot remove a killed helper's socket: {error}"));
            }
            _ => {}
        }
    }
    Ok(KilledStartup::Uninstalled)
}

/// Releases a conversation from starts whose helper ended or was killed before
/// its installation, for a Resume or a Close of it. Each start of a resumed
/// conversation has an ID of its own, so they are found by the conversation
/// too. One that is still changing hands settles itself. One whose helper was
/// killed while its provider may still run refuses, so that no second provider
/// starts beside it.
///
/// `reserved`: the caller already holds the reservation of `source`.
pub(in crate::host) fn release_ended_startups(
    host: &SharedHost,
    source: &Session,
    reserved: bool,
) -> Result<(), String> {
    if let Some(closed) = settle_ended_startups(host, source, reserved)? {
        forget_startup(host, &closed.startup.source, &closed.startup.context);
    }
    Ok(())
}

/// Lets go of starts of `source`, or of its conversation, whose daemon ended
/// before it installed their helper. The helper leaves with that daemon and
/// has no retirement to give, so its pending census entry would hold the
/// conversation until this computer restarts.
///
/// Promotion precedes any input, so an entry still pending never ran a turn.
/// Its helper, its provider and everything in their process groups and
/// sessions must be gone; while anything is left, or that cannot be read, the
/// entry stays and the checks that follow refuse as before. This grants nothing
/// and refuses nothing itself, so what it cannot read is left to those checks.
pub(in crate::host::chat) fn forget_lost_startups(host: &SharedHost, source: &Session) {
    if !chat::runtime::supports_retained_json_lines(source.launch.provider) {
        return;
    }
    let proof = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state.shutting_down() {
            return;
        }
        state.proof().clone()
    };
    let Ok(registry) = crate::host::agent_execution::registry(host) else {
        return;
    };
    let mut after = None;
    loop {
        let page = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .native_actor_ownerships_in(after, 128, ActorCensus::Boot(&proof.boot_id));
        let page = match page {
            Ok(page) if page.is_empty() => return,
            Ok(page) => page,
            Err(error) => {
                tracing::warn!(session = %source.id, %error, "Starts lost with an earlier daemon could not be read; they stay recorded");
                return;
            }
        };
        for ownership in page {
            after = Some(ownership.actor());
            let id = ownership.source().id;
            if !ownership.is_pending()
                || ownership.owner().boot != proof.boot_id
                || !(id == source.id
                    || same_conversation(&ownership.source().launch, &source.launch))
            {
                continue;
            }
            {
                // A start this daemon knows of settles itself.
                let state = host.lock().unwrap_or_else(|p| p.into_inner());
                if state.native_actor_startups.contains_key(&id)
                    || state.chat_spawning.contains_key(&id)
                    || state.chats.contains_key(&id)
                {
                    continue;
                }
            }
            match Handle::inspect_abandoned_actor(ownership.owner(), &proof) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(error) => {
                    tracing::warn!(actor = %ownership.actor(), %error, "Whether an uninstalled helper ended is unknown; its start stays recorded");
                    continue;
                }
            }
            // This keeps an entry that has a journal or a retirement.
            if let Err(error) = registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .forget_uninstalled_native_actor(
                    &chat::runtime::ActorIdentity {
                        instance: ownership.actor(),
                        record: ownership.owner().clone(),
                    },
                    ownership.source(),
                )
            {
                tracing::warn!(actor = %ownership.actor(), %error, "An uninstalled helper's start was not released");
                continue;
            }
            // Its record would otherwise read as an owner to reconnect to.
            if let Err(error) = chat::native_holder::retire_abandoned(ownership.owner()) {
                tracing::warn!(actor = %ownership.actor(), %error, "An uninstalled helper's record was not retired");
            }
        }
    }
}

/// Lets go of starts in the directories `within` names whose helper ended or
/// was killed and that no agent, launch or pane names. A start that was to
/// reopen a conversation is one once it fails: opening the conversation again
/// lets go of it, but an agent or pane closed since never does. One that
/// something still runs of stays, as does one that is changing hands.
pub(in crate::host) fn release_abandoned_startups(
    host: &SharedHost,
    within: impl Fn(&std::path::Path) -> bool,
) -> Result<(), String> {
    let mut failed: Vec<_> = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        state
            .native_actor_startups
            .values()
            .filter(|pending| {
                !pending.local
                    && !state.chat_spawning.contains_key(&pending.source.id)
                    && !state.chats.contains_key(&pending.source.id)
            })
            .map(|pending| {
                (
                    pending.source.clone(),
                    pending.working_directory().to_owned(),
                )
            })
            .collect()
    };
    // Outside the lock: `within` may read the disk.
    failed.retain(|(_, directory)| within(directory));
    if failed.is_empty() {
        return Ok(());
    }
    let registry = crate::host::agent_execution::registry(host)?;
    for (source, _) in failed {
        let named = {
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            registry.agent_for_session(source.id)?.is_some()
                || registry.has_agent_launch_for_session(source.id)?
                || registry.chat_pane_descriptor(source.id)?.is_some()
        };
        if !named && let Err(error) = release_ended_startups(host, &source, false) {
            tracing::warn!(chat = %source.id, %error, "A failed start was not released");
        }
    }
    Ok(())
}

/// [`release_ended_startups`] for a Close of `source`. Its own start that was
/// never installed is returned, still registered: nothing else proves that
/// this conversation ended, so the Close forgets it only once it is done.
pub(in crate::host::chat) fn settle_ended_startups(
    host: &SharedHost,
    source: &Session,
    reserved: bool,
) -> Result<Option<ClosedStartup>, String> {
    let starts: Vec<_> = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state.shutting_down() {
            // The exit settles every start itself.
            return Ok(None);
        }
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
    let mut own = None;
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
        let uninstalled = match settle_killed_startup(host, &pending.context)? {
            KilledStartup::Uninstalled => true,
            KilledStartup::Installed => {
                // No chat took it over, so nothing else retires its record.
                if let Some(identity) = pending.context.retained_startup_identity() {
                    chat::native_holder::retire_abandoned(&identity.record)?;
                }
                forget_startup(host, &pending.source, &pending.context);
                false
            }
            KilledStartup::Reports => clear_uninstalled_startup(host, &pending.context)?,
            KilledStartup::Running => {
                return Err(super::super::lost_execution_refusal(
                    &pending.source,
                    super::super::Holds::Running,
                ));
            }
        };
        if uninstalled && id == source.id && pending.matches(source) {
            own = Some(ClosedStartup {
                startup: pending,
                outcome: chat::protocol::LaunchOutcome::TeardownProved,
            });
        } else if uninstalled {
            forget_startup(host, &pending.source, &pending.context);
        }
    }
    Ok(own)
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
                KilledStartup::Reports | KilledStartup::Running | KilledStartup::Installed => {
                    Err(error)
                }
            };
        }
    };
    clear_uninstalled_startup(host, context)?;
    Ok(outcome)
}

/// Ends the helper of a start that failed before its installation, so that the
/// conversation can be started again. One that isn't proved to have ended keeps
/// its registration, for the next start or a close to settle. The daemon's exit
/// settles its own.
pub(in crate::host::chat) fn end_uninstalled_startup(
    host: &SharedHost,
    source: &Session,
    context: &Arc<chat::protocol::ExecutionContext>,
) {
    if context.startup_cancel_requested() {
        return;
    }
    match prove_startup_cleanup(host, context) {
        Ok(_) => forget_startup(host, source, context),
        Err(error) => {
            tracing::warn!(chat = %source.id, %error, "The helper of a failed start was not released");
        }
    }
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
