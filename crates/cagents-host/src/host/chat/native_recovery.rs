//! Reattach only authenticated, still-owned provider servers. A saved recipe
//! never authorizes launching a replacement for a lost durable server.
use super::*;
use crate::{
    daemon::holder_registry::{self as registry, Kind},
    diagnostics::{AdoptionProblem as Problem, AdoptionStep as Step},
    host::{steps, taking_up::Left},
};
use chat::protocol::SetupError;
use std::sync::atomic::{AtomicU64, Ordering};

pub(super) fn workspace_defers_adoption(host: &SharedHost, client: ClientId) -> bool {
    #[cfg(target_os = "linux")]
    {
        client == 0
            && host
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .workspace_reopening
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (host, client);
        false
    }
}

fn read_retained_workspace<T>(
    registry: Option<&super::super::agent_execution::SharedRegistry>,
    read: impl FnOnce(&super::super::model::Registry) -> Result<T, String>,
) -> Result<T, SetupError> {
    match registry {
        Some(registry) => read(&registry.lock().unwrap_or_else(|p| p.into_inner())),
        #[cfg(target_os = "linux")]
        None => super::super::model::Registry::read_reopening_workspace(read),
        #[cfg(not(target_os = "linux"))]
        None => Err("The agent execution registry is unavailable".into()),
    }
    .map_err(SetupError::Unavailable)
}

#[cfg(test)]
mod paired_projection_tests;
#[cfg(test)]
mod settled_retry_tests;

#[cfg(test)]
thread_local! {
    static BEFORE_PUBLICATION: std::cell::RefCell<Option<Box<dyn FnOnce(&SharedHost)>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
struct BeforePublicationHook(std::marker::PhantomData<std::rc::Rc<()>>);

#[cfg(test)]
impl Drop for BeforePublicationHook {
    fn drop(&mut self) {
        BEFORE_PUBLICATION.with(|slot| slot.borrow_mut().take());
    }
}

#[cfg(test)]
fn before_publication_for_test(
    action: impl FnOnce(&SharedHost) + 'static,
) -> BeforePublicationHook {
    BEFORE_PUBLICATION.with(|slot| {
        assert!(
            slot.borrow().is_none(),
            "native publication hook already owned"
        );
        *slot.borrow_mut() = Some(Box::new(action));
    });
    BeforePublicationHook(std::marker::PhantomData)
}

#[cfg(test)]
fn project_paired_terminal(
    state: &HostState,
    terminal: &crate::model::TerminalSession,
    paired_holder: Option<&crate::terminal::holder::Record>,
    proof: &HostSessionProof,
) -> Result<
    (
        crate::model::TerminalSession,
        crate::terminal::TerminalHandle,
    ),
    String,
> {
    project_paired_terminal_for_start(state, terminal, paired_holder, proof)
        .map_err(|error| error.to_string())
}

fn project_paired_terminal_for_start(
    state: &HostState,
    terminal: &crate::model::TerminalSession,
    paired_holder: Option<&crate::terminal::holder::Record>,
    proof: &HostSessionProof,
) -> Result<
    (
        crate::model::TerminalSession,
        crate::terminal::TerminalHandle,
    ),
    SetupError,
> {
    // Raw terminal records retain their original custody descriptor. Current
    // ownership comes from the same authenticated worker, not that old proof.
    let current = state.terminals.get(&terminal.id).ok_or_else(|| {
        SetupError::Unavailable(
            "The paired terminal could not be recovered; native ownership was preserved".into(),
        )
    })?;
    if current.handle.holder_identity().is_none() {
        return Err(SetupError::Unavailable(
            "The paired terminal could not be recovered; native ownership was preserved".into(),
        ));
    }
    if current.handle.holder_identity() != paired_holder
        || current.session.launch != terminal.launch
        || current.session.owned_codex_listener != terminal.owned_codex_listener
    {
        return Err(
            "The paired terminal could not be recovered; native ownership was preserved".into(),
        );
    }
    let projected = state
        .native_terminal_projection(terminal.id)
        .map_err(SetupError::Unavailable)?;
    if projected.continuity.live_proof().as_ref() != Some(proof) {
        return Err(SetupError::Unavailable(
            "The paired terminal belongs to a different daemon owner".into(),
        ));
    }
    Ok((projected, current.handle.clone()))
}

fn pair_projection_is_current(
    state: &HostState,
    terminal: Option<&crate::model::TerminalSession>,
    handle: Option<&crate::terminal::TerminalHandle>,
) -> bool {
    match (terminal, handle) {
        (None, None) => true,
        (Some(terminal), Some(handle)) => {
            state.terminals.get(&terminal.id).is_some_and(|current| {
                current.handle.same_worker(handle)
                    && state
                        .native_terminal_projection(terminal.id)
                        .is_ok_and(|projected| projected == *terminal)
            })
        }
        _ => false,
    }
}

fn restored_thread_ready(handle: &Handle, expected: Option<&str>) -> Result<bool, String> {
    match handle.confirmed_session_id() {
        None => Ok(false),
        Some(actual) if Some(actual.as_str()) != expected => {
            Err("Retained server confirmed a different conversation".into())
        }
        // Confirmation and durable capability are published separately. Until
        // both arrive, UpdateSource's unsupported no-op is not an ownership ACK.
        Some(_) => Ok(matches!(
            handle.native_continuity(),
            chat::NativeContinuity::Durable { .. }
        )),
    }
}

/// Diagnostic data only: it never authorizes attaching, launching or cleanup.
/// Keep hashes rather than another copy of launch environments for every alias.
#[derive(Default)]
pub(in crate::host) struct AdoptionFailures(std::collections::VecDeque<AdoptionFailure>);

struct AdoptionFailure {
    id: TerminalId,
    sources: Vec<[u8; 32]>,
    reason: String,
}

impl AdoptionFailures {
    pub(in crate::host) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    const LIMIT: usize = 128;
    const MESSAGE_BYTES: usize = 4096;

    fn source_key(source: &Session) -> Option<[u8; 32]> {
        use sha2::{Digest, Sha256};
        Some(Sha256::digest(serde_json::to_vec(source).ok()?).into())
    }

    fn remember(&mut self, id: TerminalId, sources: Vec<[u8; 32]>, reason: &str) {
        self.clear(id);
        if self.0.len() == Self::LIMIT {
            self.0.pop_front();
        }
        self.0.push_back(AdoptionFailure {
            id,
            sources,
            reason: reason[..reason.floor_char_boundary(Self::MESSAGE_BYTES)].into(),
        });
    }

    pub(super) fn get(&self, source: &Session) -> Option<&str> {
        let key = Self::source_key(source)?;
        self.0
            .iter()
            .find(|failure| failure.id == source.id && failure.sources.contains(&key))
            .map(|failure| failure.reason.as_str())
    }

    /// Explains a refusal to every descriptor a trusted upgrade checkpoint
    /// issued for this conversation, unless its authenticated holder already
    /// did. A refusal can precede holder authentication, as when the holder
    /// is gone, and the checkpoint is then the only authority on its aliases.
    pub(in crate::host) fn remember_upgrade(
        &mut self,
        saved: &crate::upgrade::handoff::Chat,
        reason: &str,
    ) {
        if self.get(&saved.source).is_some() {
            return;
        }
        let sources = saved
            .previous_sources
            .iter()
            .map(|previous| &previous.source)
            .chain(std::iter::once(&saved.source))
            .filter_map(Self::source_key)
            .collect();
        self.remember(saved.source.id, sources, reason);
    }

    pub(in crate::host) fn clear(&mut self, id: TerminalId) {
        self.0.retain(|failure| failure.id != id);
    }
}

#[cfg(test)]
pub(super) fn restore(
    host: &SharedHost,
    client: ClientId,
    source: &Session,
) -> Result<ServerResponse, String> {
    restore_with_admission_for_start(host, client, source, None).map_err(|error| error.message)
}

pub(super) fn restore_for_start(
    host: &SharedHost,
    client: ClientId,
    source: &Session,
) -> Result<ServerResponse, ProtocolError> {
    restore_with_admission_for_start(host, client, source, None)
}

/// Internal adoption entrypoint for callers that discard the presentation
/// snapshot (e.g. upgrade restore). Returns `Ok(())` without issuing a
/// `"snapshot"` RPC.
pub(super) fn restore_without_snapshot(host: &SharedHost, source: &Session) -> Result<(), String> {
    host.lifecycle()
        .taking_up()
        .restoring_chat(source.id, source.launch.provider, || {
            restore_without_snapshot_for_start(host, source)
        })
        .map_err(|error| error.message)
}

/// Internal adoption entrypoint for callers that discard the presentation
/// snapshot while keeping structured `ProtocolError` classification.
pub(super) fn restore_without_snapshot_for_start(
    host: &SharedHost,
    source: &Session,
) -> Result<(), ProtocolError> {
    restore_with_policy_for_start(
        host,
        0,
        source,
        None,
        false,
        super::retained_actor::SnapshotDelivery::Discard,
        Preloaded::default(),
    )
    .map(|_| ())
}

/// A Ready checkpoint proves the exact prior daemon issued this retained
/// source. An older unavailable-history floor must not prevent authenticating
/// its still-owned provider. This retained-owner path never replays a recipe.
pub(in crate::host) fn restore_ready_checkpoint(
    host: &SharedHost,
    source: &Session,
    checkpoint: &crate::upgrade::handoff::Checkpoint,
) -> Result<ServerResponse, String> {
    checkpoint.require_ready()?;
    if !source.native_continuity.retains_provider()
        || source.proof.as_ref() != Some(&checkpoint.proof)
        || !checkpoint.chats.iter().any(|chat| &chat.source == source)
    {
        return Err("The Ready checkpoint does not identify this exact retained source".into());
    }
    restore_with_policy(
        host,
        0,
        source,
        None,
        true,
        super::retained_actor::SnapshotDelivery::Discard,
    )
}

pub(super) fn restore_with_admission_for_start(
    host: &SharedHost,
    client: ClientId,
    source: &Session,
    admission: Option<capacity::Reservation>,
) -> Result<ServerResponse, ProtocolError> {
    restore_with_policy_for_start(
        host,
        client,
        source,
        admission,
        false,
        super::retained_actor::SnapshotDelivery::Attached,
        Preloaded::default(),
    )
}

/// Tries the console of the held agent `id` once more, for whoever opens its
/// pane or conversation. Does nothing for an ID no agent is held under.
///
/// Its helper was authenticated when the hold began, so an unavailable-history
/// floor does not prevent authenticating it again. Nothing is launched but the
/// console it is owed.
pub(in crate::host) fn reconnect_held_agent(
    host: &SharedHost,
    id: TerminalId,
) -> Result<(), ProtocolError> {
    if !host.lifecycle().holds_originals() {
        return Ok(());
    }
    let source = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let Some(source) = state
            .awaiting_console(id)
            .and_then(|held| held.sources.last().cloned())
        else {
            return Ok(());
        };
        source
    };
    let Err(failure) = restore_with_policy_for_start(
        host,
        0,
        &source,
        None,
        true,
        super::retained_actor::SnapshotDelivery::Discard,
        Preloaded::default(),
    ) else {
        return Ok(());
    };
    let state = host.lock().unwrap_or_else(|p| p.into_inner());
    // Another request is reconnecting or closing it, or already did.
    if state.chat_spawning.contains_key(&id) || state.native_closing.contains_key(&id) {
        return Err(failure);
    }
    if state.chats.contains_key(&id) {
        return Ok(());
    }
    let ended = state
        .held_agent(id)
        .is_some_and(|held| !held.helper.is_current());
    if ended {
        // Nothing else says that its helper has died, so the windows would go
        // on showing the agent as running.
        state.watchers_state.notifications_changed();
    }
    // Asking again at once would fail the same way, so this says how to end
    // the hold as well as what failed.
    Err(state.held_agent(id).map_or(failure.clone(), |held| {
        super::super::recovery_admission::still_held(held, failure.message)
    }))
}

#[derive(Default)]
struct Preloaded<'a> {
    floor: Option<&'a crate::upgrade::floor::Ledger>,
    record: Option<&'a registry::Record>,
    inspection: Option<Box<chat::runtime::ActorInspection>>,
}

fn restore_with_policy(
    host: &SharedHost,
    client: ClientId,
    source: &Session,
    admission: Option<capacity::Reservation>,
    previously_adopted: bool,
    delivery: super::retained_actor::SnapshotDelivery,
) -> Result<ServerResponse, String> {
    host.lifecycle()
        .taking_up()
        .restoring_chat(source.id, source.launch.provider, || {
            restore_with_policy_for_start(
                host,
                client,
                source,
                admission,
                previously_adopted,
                delivery,
                Preloaded::default(),
            )
        })
        .map_err(|error| error.message)
}

fn restore_with_policy_for_start(
    host: &SharedHost,
    client: ClientId,
    source: &Session,
    mut admission: Option<capacity::Reservation>,
    previously_adopted: bool,
    delivery: super::retained_actor::SnapshotDelivery,
    preloaded: Preloaded<'_>,
) -> Result<ServerResponse, ProtocolError> {
    // Reading the floor can fail transiently. A source the floor fences
    // cannot clear that fence by repeating the same request. When no floor is
    // preloaded, always load it before consulting `previously_adopted` so a
    // corrupt or unreadable floor is reported in the same order.
    let blocked = match preloaded.floor {
        Some(ledger) => ledger.blocks_id(source.id),
        None => crate::upgrade::floor::load()
            .map_err(retryable_unavailable)?
            .blocks_id(source.id),
    };
    if blocked && !previously_adopted {
        return Err(unavailable(
            "This conversation was stopped for the update; its earlier provider is not attached",
        ));
    }
    // Main's durable holder format has no immutable account-home proof.
    super::super::account_lifecycle::ensure_idle(host)?;
    let (proof, predecessor) = {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        require_unreserved_terminals(&state, source)?;
        if state.shutting_down()
            || (state.chat_spawning.contains_key(&source.id) && admission.is_none())
            || state.native_closing.contains_key(&source.id)
            || retained_actor::local_startup_conflicts(&state, source, None)
        {
            return Err(retryable_unavailable(
                "Native holder adoption is unavailable while another transition is pending",
            ));
        }
        if state
            .chats
            .get(&source.id)
            .is_some_and(|record| record.handle().owns_work())
        {
            return Err(retryable_unavailable(
                "The native conversation already has a live actor; attach to it",
            ));
        }
        if state.chat_handoffs.contains_key(&source.id)
            || state.chats.values().any(|record| {
                record.handle().owns_work()
                    && same_conversation(&record.session().launch, &source.launch)
            })
            || state.chat_spawning.owners().any(|pending| {
                pending.id != source.id && same_conversation(&pending.launch, &source.launch)
            })
        {
            return Err(retryable_unavailable(
                "Native conversation ownership or capacity prevents adoption",
            ));
        }
        // A prepublication failure still owns a slot. Only its complete issued
        // source may reuse that slot, even when the daemon has spare capacity.
        // This is admission bookkeeping; restore_reserved still authenticates
        // the retained holder before it can publish an actor.
        let retained_startup = if let Some(pending) = state.native_actor_startups.get(&source.id) {
            if &pending.source != source {
                return Err(error(
                    "The retained startup belongs to another exact descriptor",
                ));
            }
            true
        } else {
            false
        };
        // A held agent kept its place from the moment its console failed.
        if !capacity::holding(&state, &source.id)
            && admission.is_none()
            && !retained_startup
            && state.awaiting_console(source.id).is_none()
        {
            capacity::require_adoptable(&state)?;
        }
        capacity::Reservation::install(&mut admission, host, &mut state, source)?;
        state.inventory_changed();
        (
            state.proof().clone(),
            state
                .chats
                .get(&source.id)
                .map(|record| record.execution_instance()),
        )
    };
    if let Some(instance) = predecessor {
        super::super::agent_execution::flush_observations(host, source.id, instance)
            .map_err(retryable_unavailable)?;
    }
    let result = restore_reserved(
        host,
        client,
        source,
        &proof,
        predecessor,
        delivery,
        preloaded,
    )
    .map_err(setup_error);
    drop(admission);
    result
}

fn restore_reserved(
    host: &SharedHost,
    client: ClientId,
    source: &Session,
    proof: &HostSessionProof,
    predecessor: Option<uuid::Uuid>,
    delivery: super::retained_actor::SnapshotDelivery,
    preloaded: Preloaded<'_>,
) -> Result<ServerResponse, SetupError> {
    let refused = |problem| {
        if client == 0 {
            host.lifecycle().taking_up().note_adoption(
                source.id,
                Some(source.launch.provider),
                Step::RestoreChat,
                problem,
            );
        }
    };
    let (record, preinspected) = match preloaded
        .record
        .filter(|record| record.terminal == source.id)
    {
        Some(record) => (record.clone(), preloaded.inspection),
        None => {
            let directory = registry::directory(Kind::Native).map_err(SetupError::Unavailable)?;
            let record = registry::recovery_candidate(
                &registry::socket(&directory, source.id),
                Kind::Native,
            )
            .map_err(SetupError::Unavailable)?
            .ok_or_else(|| {
                if let Some(reason) = super::super::state::stopped_upgrade_reason(host, source) {
                    SetupError::Refused(ProtocolError::new(
                        ProtocolErrorCode::UpdateRestartStopped,
                        chat::update_restart_stopped(&reason),
                        true,
                    ))
                } else if source.proof.as_ref() != Some(proof)
                    && lost_daemon_chat(host, source, proof).is_some()
                {
                    // Older attach-only windows retry this refusal. Updated ones
                    // can offer an explicit reopen of this verified saved chat.
                    SetupError::Refused(ProtocolError::new(
                        ProtocolErrorCode::TerminalNotFound,
                        "This conversation stopped when the background service disconnected. Nothing was resent.",
                        true,
                    ))
                } else {
                    refused(Problem::NotFound);
                    SetupError::Unavailable(
                        "The durable native holder is unavailable; this conversation was not restarted or resent".into(),
                    )
                }
            })?;
            (record, None)
        }
    };
    if Handle::is_remote_record(&record) {
        return match preinspected {
            Some(inspection) => super::retained_actor::restore_with_inspection_for_start(
                host, client, source, proof, record, inspection, delivery,
            ),
            None => super::retained_actor::restore_for_start(
                host, client, source, proof, record, delivery,
            ),
        };
    }
    if chat::runtime::supports_retained_json_lines(source.launch.provider) {
        refused(Problem::NotSupported);
        return Err("The retained actor owner uses an unsupported private protocol; its owner and evidence were preserved".into());
    }
    let execution_registry = if workspace_defers_adoption(host, client) {
        None
    } else {
        Some(super::super::agent_execution::registry(host).map_err(SetupError::Unavailable)?)
    };
    let mut requested = vec![source.clone()];
    let retained = read_retained_workspace(execution_registry.as_ref(), |registry| {
        registry.retained_agent_sources(source.id)
    })?;
    for retained in retained {
        if let crate::agent_execution::HostedSession::Chat(session) = retained
            && !requested.contains(&session)
        {
            requested.push(session);
        }
    }
    // This private RPC still exposes operational failures as strings. Keep
    // Retry conservatively; the explicit descriptor/holder checks below are
    // permanent refusals and no failure authorizes a replacement provider.
    let (recovery, exited) = chat::native_holder::inspect_sources(&record, proof, &requested)
        .map_err(SetupError::Unavailable)?;
    if !recovery.recognizes(source) {
        refused(Problem::SessionMismatch);
        return Err("Native holder does not recognize this exact issued descriptor".into());
    }
    if exited {
        refused(Problem::ProviderExited);
        // Only a window shows the whole report. What the daemon itself asks
        // for, as client 0, it logs and keeps with the update's evidence.
        // Capture the exit diagnostic before releasing, since retiring
        // discovery removes the holder's exit note.
        let report = if client == 0 {
            chat::native_holder::exit_status_report
        } else {
            chat::native_holder::exit_report
        }(&record, recovery.server_process.as_ref());
        match release_exited_codex_holder(host, &record, &recovery, source, proof) {
            Ok(()) => {
                host.lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .settle_native_adoption(source.id);
            }
            Err(release_error) => {
                tracing::warn!(
                    session = %source.id,
                    error = %release_error,
                    "could not release exited Codex native holder"
                );
            }
        }
        return Err(SetupError::Invalid(report));
    }
    let result = restore_authenticated(
        host,
        client,
        source,
        proof,
        &record,
        &recovery,
        execution_registry.as_ref(),
        predecessor,
        delivery,
    );
    let failure_sources = result.as_ref().err().map(|_| {
        // A failure should remain visible to panes that hold any exact issued
        // alias. Read that list only after a refusal, as it can be large.
        let all = chat::native_holder::inspect(&record, proof)
            .ok()
            .map(|(all, _)| all)
            .filter(|all| all.recognizes(source));
        let issued = all.as_ref().unwrap_or(&recovery);
        issued
            .previous_sources
            .iter()
            .chain(std::iter::once(&issued.source))
            .filter_map(AdoptionFailures::source_key)
            .collect()
    });
    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
    match &result {
        Ok(_) => state.settle_native_adoption(source.id),
        Err(reason) => state.native_adoption_failures.remember(
            source.id,
            failure_sources.unwrap_or_default(),
            &reason.to_string(),
        ),
    }
    drop(state);
    if result.is_ok() {
        super::super::state::retire_unattached_upgrade_chat(host, source.id);
    }
    result
}

/// The chat as its agent holds it from an earlier daemon, where `source` is that
/// chat and has no other kind of owner that can be reattached. An explicit start
/// may name it with the current daemon's proof, as ordinary saved-conversation
/// restore does. Where the agent's record has no name for the conversation, its
/// pane may have it.
pub(super) fn lost_daemon_chat(
    host: &SharedHost,
    source: &Session,
    proof: &HostSessionProof,
) -> Option<Session> {
    if !super::ran_in_daemon(source.launch.provider)
        || source.native_continuity.retains_provider()
        || source.terminal.is_some()
        || source.owned_codex_listener.is_some()
        || source
            .launch
            .session_id
            .as_deref()
            .is_none_or(str::is_empty)
    {
        return None;
    }
    let registry = super::super::agent_execution::registry(host).ok()?;
    let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    let agent = registry.agent_for_session(source.id).ok()??;
    let Some(crate::agent_execution::HostedSession::Chat(held)) = agent.session else {
        return None;
    };
    if !held
        .proof
        .as_ref()
        .is_some_and(|saved| saved.is_complete() && saved != proof)
    {
        return None;
    }
    let mut expected = held.clone();
    if source.proof.as_ref() == Some(proof) {
        expected.proof = source.proof.clone();
    }
    if expected.launch.session_id.is_none() {
        let pane = registry.chat_pane_descriptor(source.id).ok()??;
        expected.launch.session_id = pane.launch.session_id;
    }
    (agent.console.is_none()
        && expected == *source
        && registry
            .pending_agent_launch(agent.id)
            .is_ok_and(|pending| pending.is_none()))
    .then_some(held)
}

/// What still names the chat that a lost daemon ran, where [`lost_daemon_chat`]
/// is `held` for `source`: its agent does, and its pane, which may have the
/// conversation's name where the agent doesn't.
pub(super) fn lost_daemon_sources(held: &Session, source: &Session) -> Vec<Session> {
    let saved = Session {
        proof: held.proof.clone(),
        ..source.clone()
    };
    if saved == *held {
        vec![saved]
    } else {
        vec![held.clone(), saved]
    }
}

fn restore_authenticated(
    host: &SharedHost,
    client: ClientId,
    source: &Session,
    proof: &HostSessionProof,
    record: &registry::Record,
    recovery: &chat::native_holder::Recovery,
    execution_registry: Option<&super::super::agent_execution::SharedRegistry>,
    predecessor: Option<uuid::Uuid>,
    delivery: super::retained_actor::SnapshotDelivery,
) -> Result<ServerResponse, SetupError> {
    let mut retained: Vec<_> = recovery
        .previous_sources
        .iter()
        .cloned()
        .chain(std::iter::once(recovery.source.clone()))
        .map(crate::agent_execution::HostedSession::Chat)
        .collect();
    // Even while the workspace writer reopens, the attached provider keeps
    // the original directory policy checked against its authenticated aliases.
    let directory = read_retained_workspace(execution_registry, |registry| {
        registry.retained_agent_directory(&retained)
    })?;
    let project = trust::taken_up(host, &recovery.source, &recovery.project_limits, || {
        read_retained_workspace(execution_registry, |registry| {
            Ok(trust::registered(registry, &recovery.source))
        })
    })?;
    let (mut spec, mut adapter) =
        chat::protocol::codex::create_restored_for_start(recovery, project)?;
    spec.environment = recovery.execution_environment.0.clone();
    spec.execution =
        directory.map(|identity| Arc::new(chat::protocol::ExecutionContext::restored(identity)));
    spec.messages = crate::host::agent_execution::mailbox::recognizer(host, recovery.source.id);
    let execution_context = spec.execution.clone();
    let mut initial = adapter.initialize_for_start()?;
    let store = chat::runtime::preflight_retained_for_start(&spec, &mut initial)?;
    // Import the full authenticated lineage once for publication. Some aliases
    // can be newer than the last recovered checkpoint after a daemon crash.
    let (holder, recovery) =
        chat::native_holder::adopt(record, source, proof).map_err(SetupError::Unavailable)?;
    let mut session = recovery.source.clone();
    let execution_console = recovery.execution_console.clone();
    let paired_holder = recovery.paired_holder.clone();
    let expected_thread = recovery.confirmed_thread.clone();
    let boot = &record.boot;
    let server_process = recovery
        .server_process
        .clone()
        .unwrap_or_else(|| record.root.clone());
    let mut sources = recovery.previous_sources.clone();
    sources.push(recovery.source.clone());
    let weak = Arc::downgrade(host);
    let id = session.id;
    let execution_instance = uuid::Uuid::new_v4();
    let handle = Handle::start_adopted(
        &host.services().chat_workers(),
        spec,
        adapter,
        initial,
        store,
        recovery,
        holder,
        move |update| changed_owned(&weak, id, execution_instance, update),
    )
    .map_err(SetupError::Unavailable)?;
    // Installation is still reversible: close drops only this new connection
    // until the exact server confirms the retained thread and the host owns it.
    let progress = |step, problem| {
        if client == 0 {
            host.lifecycle().taking_up().note_adoption(
                source.id,
                Some(source.launch.provider),
                step,
                problem,
            );
        }
    };
    let confirmation = |problem| progress(Step::ConfirmChat, problem);
    confirmation(Problem::NotFinished);
    let confirmed = (|| {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if crate::daemon::termination_requested()
                || host
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .shutting_down()
            {
                return Err(SetupError::Unavailable(
                    "Daemon shutdown interrupted native adoption".into(),
                ));
            }
            if let Some(error) = handle.failure() {
                confirmation(Problem::ProviderFailed);
                return Err(SetupError::Unavailable(error));
            }
            if handle.is_completed() {
                confirmation(Problem::ProviderExited);
                return Err(SetupError::Unavailable(
                    "Retained server disconnected during adoption".into(),
                ));
            }
            if restored_thread_ready(&handle, expected_thread.as_deref())
                .inspect_err(|_| confirmation(Problem::ConversationChanged))
                .map_err(SetupError::Invalid)?
            {
                return Ok(());
            }
            if Instant::now() >= deadline {
                confirmation(Problem::ProviderNotReady);
                return Err(SetupError::Unavailable(
                    "Retained server did not confirm durable continuity for its thread within 30 seconds".into(),
                ));
            }
            thread::sleep(Duration::from_millis(20));
        }
    })();
    if let Err(error) = confirmed {
        // A responsive process is not proof of an attachable conversation.
        // In particular, Codex can retain metadata while removed account
        // storage makes its rollout unavailable. Preserve its owner without
        // claiming a live attachment or recreating the missing account.
        let message = match handle.close() {
            Ok(()) => format!(
                "Cannot reattach the retained native conversation: {error}. Provider ownership was preserved; no replacement was started or prompt resent"
            ),
            Err(cleanup) => format!(
                "Cannot reattach the retained native conversation: {error}. Local attachment cleanup is unconfirmed: {cleanup}; no replacement was started or prompt resent"
            ),
        };
        return Err(match error {
            SetupError::Invalid(_) => SetupError::Invalid(message),
            SetupError::Unavailable(_) => SetupError::Unavailable(message),
            SetupError::Refused(error) => SetupError::Refused(ProtocolError { message, ..error }),
        });
    }
    progress(Step::RestoreChat, Problem::NotFinished);
    let paired = (|| {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state.shutting_down() {
            return Err(SetupError::Unavailable(
                "Daemon shutdown interrupted native adoption".into(),
            ));
        }
        let Some(terminal) = &mut session.terminal else {
            return Ok(None);
        };
        // Terminal recovery has already authenticated its own holder lineage.
        // Keep that exact worker through the native holder's acknowledgment;
        // an equal recipe alone cannot authorize a concurrent replacement.
        let (projected, worker) =
            project_paired_terminal_for_start(&state, terminal, paired_holder.as_ref(), proof)?;
        **terminal = projected;
        Ok(Some(worker))
    })();
    let paired = match paired {
        Ok(paired) => paired,
        Err(error) => {
            let _ = handle.close();
            return Err(error);
        }
    };
    if let Err(error) = handle.update_native_source(
        session.clone(),
        execution_console.clone(),
        paired
            .as_ref()
            .and_then(|handle| handle.holder_identity().cloned()),
    ) {
        let _ = handle.close();
        return Err(SetupError::Unavailable(error));
    }
    retained.extend(
        sources
            .iter()
            .cloned()
            .map(crate::agent_execution::HostedSession::Chat),
    );
    let adopted = execution_registry.map_or(Ok(false), |registry| {
        registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .adopt_authenticated_agent_session(
                &retained,
                &crate::agent_execution::HostedSession::Chat(session.clone()),
            )
    });
    let adopted = match adopted {
        Ok(adopted) => adopted,
        Err(error) => {
            let _ = handle.close();
            return Err(SetupError::Unavailable(error));
        }
    };
    if let Some(previous) = host.chat_presentation().handle(id) {
        handle.continue_from(previous.seen_generation());
    }
    let state = host.lock().unwrap_or_else(|p| p.into_inner());
    let pair_unchanged =
        pair_projection_is_current(&state, session.terminal.as_deref(), paired.as_ref());
    if state.shutting_down()
        || !pair_unchanged
        || require_unreserved_terminals(&state, &session).is_err()
    {
        drop(state);
        let _ = handle.close();
        return Err(SetupError::Unavailable(
            "Native adoption was interrupted before its paired ownership could be installed".into(),
        ));
    }
    let previous_sources = retained_upgrade_sources(sources, &session);
    let subscribers = if client == 0 {
        BTreeMap::new()
    } else {
        BTreeMap::from([(client, false)])
    };
    let observations = if client == 0 {
        BTreeMap::new()
    } else {
        let observation = Observation {
            after_generation: handle.observe_next_update(),
            ..Observation::default()
        };
        BTreeMap::from([(client, observation)])
    };
    let stream = super::presentation::ChatStream::shared(
        handle.clone(),
        execution_instance,
        &session,
        subscribers,
        observations,
    );
    let record = Record {
        console_recipe: execution_console,
        paired_terminal: paired,
        source_process: None,
        stream,
        completion_observed: false,
    };
    drop(state);
    let response = match super::retained_actor::deliver_adoption_snapshot(
        delivery,
        &record.session(),
        &record.handle(),
    ) {
        Ok(response) => response,
        Err(error) => {
            // Finish detaching this uncommitted connection before another
            // adoption can use the same holder.
            handle.close().map_err(|cleanup| {
                SetupError::Unavailable(format!(
                    "{error}. Local attachment cleanup is unconfirmed: {cleanup}"
                ))
            })?;
            return Err(error);
        }
    };
    #[cfg(test)]
    BEFORE_PUBLICATION.with(|slot| {
        if let Some(action) = slot.borrow_mut().take() {
            action(host);
        }
    });
    // Resolve automation ownership outside HostState and before publishing
    // `stream` into `chats`, so reconciliation never widens the live-callback
    // window with a SQLite read and still fails closed during workspace reopen.
    let automation_owned = automation_owns_attention(host, id);
    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
    let pair_current = pair_projection_is_current(
        &state,
        record.session().terminal.as_deref(),
        record.paired_terminal.as_ref(),
    );
    let current = state.chats.get(&id);
    if state.shutting_down()
        || require_unreserved_terminals(&state, &record.session()).is_err()
        || state.proof() != proof
        || current.map(|current| current.execution_instance()) != predecessor
        || current.is_some_and(|current| current.handle().owns_work())
        || !pair_current
    {
        drop(state);
        let _ = record.handle().close();
        return Err(SetupError::Unavailable(
            "Native adoption changed before attachment publication".into(),
        ));
    }
    // This path constructs a Local adopted handle: committing is an atomic
    // flag, not a holder RPC. Keep it uncommitted through every refusal above
    // so dropping the failed attachment preserves the original provider.
    record
        .handle()
        .commit_native_installation()
        .map_err(SetupError::Unavailable)?;
    if let Some(previous) = state.chats.get(&id) {
        record.carry_subscribers(previous, record.handle().observe_next_update());
    }
    let retired = state.chats.insert(id, record);
    if retired.is_some() {
        state.chat_presentation.announce_changed(id);
    }
    state.chat_reattached(id);
    if let Some(context) = execution_context {
        context.installed();
    }
    state.upgrade_chats.insert(id, previous_sources);
    #[cfg(target_os = "linux")]
    if execution_registry.is_none() {
        state
            .workspace_deferred_native
            .insert(id, execution_instance);
        state.chat_presentation.set_has_deferred_native(true);
    }
    state.inventory_changed();
    drop(state);
    drop(retired);
    reconcile_adopted_attention(
        host,
        id,
        execution_instance,
        automation_owned,
        &AdoptedAttentionIdentity {
            boot,
            server: &server_process,
            thread: expected_thread.as_deref(),
        },
    );
    // The agent's record, and possibly its pane, now name the successor, which
    // is installed; watching windows learn it from the edge. A refusal above
    // leaves the change for the next announcement.
    if adopted && let Some(registry) = execution_registry {
        super::super::agent_execution::announce(host, registry);
    }
    Ok(response)
}

/// Durable identity for a retained Codex server process, used to derive
/// stable evidence keys for status-only waiting states across daemon restarts
/// without depending on per-adoption `execution_instance` UUIDs.
struct AdoptedAttentionIdentity<'a> {
    boot: &'a crate::model::BootId,
    server: &'a registry::Process,
    thread: Option<&'a str>,
}

impl AdoptedAttentionIdentity<'_> {
    fn status_key(&self, session: &Session, activity: crate::agent::ActivityState) -> String {
        let thread = self
            .thread
            .or(session.launch.session_id.as_deref())
            .unwrap_or("");
        format!(
            "adopted-waiting:status:{}:{}:{}:{thread}:{activity:?}",
            self.boot, self.server.pid, self.server.start
        )
    }
}

/// Reconciles attention notifications for a freshly adopted Codex attachment.
///
/// `Handle::start_adopted` runs `thread/resume` before `state.chats.insert`,
/// so `changed_owned` callbacks emitted during adoption find no stream yet and
/// are dropped. Conversely, an adopted server that already settled to `Idle`
/// never transitions away from the actor's initial `ActivityState::Idle`, so
/// `Update::Activity` never fires to clear a pre-crash `Waiting` badge.
fn reconcile_adopted_attention(
    host: &SharedHost,
    id: TerminalId,
    instance: uuid::Uuid,
    automation_owned: bool,
    identity: &AdoptedAttentionIdentity<'_>,
) {
    let Some(stream_arc) = host.chat_presentation().stream(id) else {
        return;
    };
    let notifications = host.services().notifications();
    let mut stream = stream_arc.lock();
    if stream.execution_instance != instance || stream.attention_observed {
        return;
    }
    let (activity, leading_request_id, content, generation) = stream.handle.attention_state();
    if activity.waits_on_user() {
        if !automation_owned && let Some(notifications) = notifications {
            let key = match leading_request_id {
                Some(request_id) => format!("adopted-waiting:{request_id}"),
                None => identity.status_key(&stream.session, activity),
            };
            let mut event = crate::notifications::Event::session(
                id,
                stream.session.launch.provider,
                stream.session.launch.recipe.working_directory.clone(),
                crate::notifications::Evidence {
                    key,
                    kind: crate::notifications::Kind::Waiting,
                },
            );
            event.content = content;
            notifications.record(event);
            stream.reconciled_waiting_generation = Some(generation);
            host.services().sandbox_approvals().provider_waiting(id);
            host.watchers().mobile_sessions_changed();
        }
        drop(stream);
        super::super::automations::prompts::wake(host);
    } else if (activity.at_rest() || activity == crate::agent::ActivityState::Working)
        && let Some(notifications) = notifications
    {
        host.services()
            .sandbox_approvals()
            .settle_provider_waiting(&stream.session, &notifications);
    }
}

pub(super) fn retained_upgrade_sources(
    sources: Vec<Session>,
    successor: &Session,
) -> Vec<crate::upgrade::handoff::ChatSource> {
    sources
        .into_iter()
        .filter(|source| source != successor)
        .filter(|source| {
            // Adopt rotates the native proof before the independently recovered
            // terminal projection is acknowledged. Holders retain that internal
            // state for exact cleanup, but no pane was issued the mismatched
            // pair. Keep it out of checkpoints, including older helper journals.
            let paired_proof = source
                .terminal
                .as_ref()
                .and_then(|terminal| terminal.continuity.live_proof());
            paired_proof.is_none_or(|proof| source.proof.as_ref() == Some(&proof))
        })
        .map(|source| crate::upgrade::handoff::ChatSource {
            // The holder authenticated these immutable aliases, including the
            // first descriptor issued before the provider named its thread.
            // Their effective continuation is the now-confirmed same thread.
            launch: successor.launch.clone(),
            source,
        })
        .collect()
}

/// Restore database authority only for attachments that this process adopted
/// while the workspace was unavailable. A new owner of the same pane ID
/// must go through its own normal registration.
#[cfg(target_os = "linux")]
pub(in crate::host) fn reconcile_reopened_authority(host: &SharedHost) -> Result<(), String> {
    use crate::agent_execution::HostedSession;

    let registry = super::super::agent_execution::registry(host)?;
    let (pending, gate) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        (
            state.workspace_deferred_native.clone(),
            Arc::clone(&state.control_gate),
        )
    };
    let mut failure = None;
    for (id, instance) in pending {
        if crate::daemon::termination_requested() {
            break;
        }
        // Keep the exact attachment through the database commit without
        // blocking shutdown if another request owns control admission.
        let Some(_admission) = gate.try_shared() else {
            return Err(
                "Control admission is busy; native authority has not finished reopening".into(),
            );
        };
        let owner = {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            if state.shutting_down() {
                break;
            }
            state
                .chats
                .get(&id)
                .filter(|record| {
                    record.execution_instance() == instance
                        && record.handle().owns_work()
                        && record.session().proof.as_ref() == Some(state.proof())
                })
                .map(|record| {
                    let retained = state
                        .upgrade_chats
                        .get(&id)
                        .into_iter()
                        .flatten()
                        .map(|alias| HostedSession::Chat(alias.source.clone()))
                        .collect::<Vec<_>>();
                    (record.session(), record.handle(), retained)
                })
        };
        if let Some((source, handle, retained)) = owner {
            if let Err(error) =
                publish_reopened_owner(host, &registry, instance, &source, &handle, &retained)
            {
                tracing::warn!(%id, %error, "cannot reopen native execution authority");
                failure.get_or_insert(error);
                continue;
            }
            if let Some(recognizer) = crate::host::agent_execution::mailbox::recognizer(host, id) {
                handle.open_retained_mailbox(recognizer);
            }
            handle.wake_retained_outcomes();
        } else {
            clear_deferred_owner(
                &mut host.lock().unwrap_or_else(|p| p.into_inner()),
                id,
                instance,
            );
        }
    }
    failure.map_or(Ok(()), Err)
}

#[cfg(target_os = "linux")]
fn publish_reopened_owner(
    host: &SharedHost,
    registry: &super::super::agent_execution::SharedRegistry,
    instance: uuid::Uuid,
    source: &Session,
    handle: &Handle,
    retained: &[HostedSession],
) -> Result<(), String> {
    use std::sync::TryLockError;

    let id = source.id;
    let agent = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .agent_for_session(id)?
        .map(|agent| agent.id);
    let gate = agent.map(|agent| super::super::agent_execution::agent_gate(host, agent));
    // Automatic cleanup uses this gate, so it cannot see a rebound agent
    // before its pending interactive claim is applied or remains protected.
    let guard = gate
        .as_ref()
        .map(|gate| match gate.try_lock() {
            Ok(guard) => Ok(guard),
            Err(TryLockError::Poisoned(error)) => Ok(error.into_inner()),
            Err(TryLockError::WouldBlock) => Err("The native agent's control is busy"),
        })
        .transpose()?;
    let successor = HostedSession::Chat(source.clone());
    let adopted = if handle.actor_identity().is_some() {
        super::retained_actor::publish_reopened_authority(handle, source, registry)?
    } else {
        registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .adopt_authenticated_agent_session(retained, &successor)?
    };
    // A person can claim it as well while an answer of theirs is noted.
    let mut noted = (false, false);
    let mut state = loop {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let owned = state.chats.get(&id).is_some_and(|record| {
            record.execution_instance() == instance
                && record.handle().same_attachment(handle)
                && record.handle().owns_work()
        });
        let claims = owned && state.workspace_deferred_interaction.get(&id) == Some(&instance);
        let used = state
            .workspace_deferred_use
            .get(&id)
            .filter(|(used, _)| owned && *used == instance)
            .map(|(_, before)| before.clone());
        if (claims, used.is_some()) == noted {
            break state;
        }
        noted = (claims, used.is_some());
        drop(state);
        let bound = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .agent_for_session(id)?;
        match (agent, bound) {
            (Some(expected), Some(bound))
                if bound.id == expected
                    && bound
                        .session
                        .as_ref()
                        .is_some_and(|bound| bound.same_process(&successor)) =>
            {
                // Only that they did something was noted.
                let did = crate::host::model::Did::Allowed;
                if claims {
                    super::super::agent_execution::claim_from_owner(
                        host, registry, &bound, did, used,
                    )?;
                } else {
                    super::super::agent_execution::note_use(host, registry, &bound, did, used)?;
                }
            }
            (None, None) => {}
            _ => {
                return Err("The native agent changed before restoring interactive control".into());
            }
        }
    };
    // Inspecting an absent claim and removing deferred admission is atomic
    // with respect to an arriving user command recording that claim.
    clear_deferred_owner(&mut state, id, instance);
    drop(state);
    drop(guard);
    if adopted || agent.is_some() {
        super::super::agent_execution::announce(host, registry);
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn clear_deferred_owner(state: &mut HostState, id: TerminalId, instance: uuid::Uuid) {
    if state.workspace_deferred_native.get(&id) == Some(&instance) {
        state.workspace_deferred_native.remove(&id);
        state.workspace_deferred_interaction.remove(&id);
        state.workspace_deferred_use.remove(&id);
        state
            .chat_presentation
            .set_has_deferred_native(!state.workspace_deferred_native.is_empty());
    }
}

/// `refused` names conversations whose reattachment this startup already
/// attempted and refused, as an upgrade restore's unattached ones: retrying
/// them at once would only repeat that refusal after another confirmation
/// wait. A later discovery still considers them.
pub(in crate::host) fn restore_orphaned_native(
    host: &SharedHost,
    refused: &[TerminalId],
) -> Result<(), String> {
    restore_orphaned_native_preserving(host, refused, &Default::default())
}

/// Retry historically adopted owners through the ordinary authentication path.
/// A failed earlier restart may have saved their history in the floor ledger;
/// that snapshot is not evidence that an original helper has stopped forever.
/// Originally paused IDs never enter this set, and no recipe is executed.
pub(in crate::host) fn restore_orphaned_native_preserving(
    host: &SharedHost,
    refused: &[TerminalId],
    preserved: &std::collections::BTreeSet<TerminalId>,
) -> Result<(), String> {
    let proof = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .proof()
        .clone();
    let directory = registry::directory(Kind::Native)?;
    let stopped = crate::upgrade::floor::load()?;
    let mut records = registry::recovery_candidates(&directory, &proof.boot_id, Kind::Native)?;
    {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        records.retain(|record| {
            if refused.contains(&record.terminal) || state.chats.contains_key(&record.terminal) {
                return false;
            }
            let blocked =
                stopped.blocks_id(record.terminal) && !preserved.contains(&record.terminal);
            if blocked {
                host.lifecycle().taking_up().note_adoption(record.terminal, None, Step::RestoreChat, Problem::StoppedForUpdate);
                tracing::warn!(name: "stopped_chat_holder_left", terminal = %record.terminal, "an update stopped this chat, so its holder is not taken up in this pass");
            }
            !blocked
        });
    }
    let taking_up = host.lifecycle().taking_up();
    taking_up.expect(records.len());
    let begun = Begun::default();
    let slowest = AtomicU64::new(0);
    let reattach = |record: &registry::Record, first: &dyn Fn(&Orphan) -> bool| {
        let began = Instant::now();
        let reattached = reattach_orphan(host, record, &proof, &stopped, preserved, first);
        slowest.fetch_max(began.elapsed().as_micros() as u64, Ordering::Relaxed);
        reattached
    };
    let done = super::super::state::side_by_side::each(&records, |record| {
        if crate::daemon::termination_requested() {
            taking_up.interrupt();
            taking_up.settled(host, Kind::Native, record.terminal, Left::Returning);
            return true;
        }
        let otherwise = match reattach(record, &|orphan| begun.first(orphan)) {
            // One that is still being reattached can fail and give its room back.
            Err(error) if error.code == ProtocolErrorCode::ChatCapacity => return false,
            Err(error) => unattached(record, &error),
            Ok(false) => return false,
            Ok(true) => Left::Refused,
        };
        taking_up.settled(host, Kind::Native, record.terminal, otherwise);
        true
    });
    for (record, _) in records.iter().zip(done).filter(|(_, done)| !done) {
        let otherwise = if crate::daemon::termination_requested() {
            taking_up.interrupt();
            Left::Returning
        } else {
            match reattach(record, &|_| true) {
                Err(error) => unattached(record, &error),
                Ok(_) => Left::Refused,
            }
        };
        taking_up.settled(host, Kind::Native, record.terminal, otherwise);
    }
    steps::took_up(steps::Helpers {
        count: records.len(),
        slowest: Duration::from_micros(slowest.into_inner()),
    });
    Ok(())
}

/// What a helper that an earlier daemon left says it has.
struct Orphan {
    source: Session,
    /// The conversation as its provider names it. The source of a chat that was
    /// started under the daemon that left doesn't name it yet.
    confirmed: Option<String>,
    /// Whether a Codex holder's provider server has already exited.
    exited: bool,
    /// Authenticated inspection of a retained helper from this discovery pass.
    inspection: Option<Box<chat::runtime::ActorInspection>>,
}

impl Orphan {
    fn names(&self) -> impl Iterator<Item = &str> {
        let launched = &self.source.launch.session_id;
        launched.iter().chain(&self.confirmed).map(String::as_str)
    }
}

/// The conversations whose reattachment has begun. Two helpers can hold one
/// conversation, and only one of them can be its writer here. The second waits
/// for what becomes of the first, which would refuse it while it is still
/// being reattached. One that has no name yet can't be told from another later
/// either, so it waits for none.
#[derive(Default)]
struct Begun(Mutex<Vec<(Provider, String)>>);

impl Begun {
    fn first(&self, orphan: &Orphan) -> bool {
        let provider = orphan.source.launch.provider;
        let mut begun = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let mut named = begun.iter().filter(|(other, _)| *other == provider);
        if named.any(|(_, taken)| orphan.names().any(|name| name == taken)) {
            return false;
        }
        begun.extend(orphan.names().map(|name| (provider, name.to_owned())));
        true
    }
}

/// How long a helper that runs its conversation itself may take to say which.
const ACTOR_INSPECTION: Duration = Duration::from_secs(5);
/// The same for one that only holds its provider, which first saves what the
/// provider said.
const HOLDER_INSPECTION: Duration = Duration::from_secs(20);

fn unattached(record: &registry::Record, error: &ProtocolError) -> Left {
    tracing::warn!(session = %record.terminal, error = %error.message, "retained native conversation could not be reattached; holder evidence preserved");
    // Room comes back too, though a client has to give it.
    if error.retryable || error.code == ProtocolErrorCode::ChatCapacity {
        Left::Returning
    } else {
        Left::Refused
    }
}

/// Asks the helper of a chat that the start left once more. The chat is
/// reattached if it answers and `admit` lets it, for as long as what that
/// returns is kept. Returns why it is still left, if it is.
pub(in crate::host) fn reattach_left<A>(
    host: &SharedHost,
    record: &registry::Record,
    proof: &HostSessionProof,
    admit: impl FnOnce() -> Option<A>,
) -> Option<Left> {
    let reattached = inspect_orphan(host, record, proof).and_then(|orphan| {
        let Some(_admitted) = admit() else {
            return Ok(false);
        };
        // The start had already found that no update stopped it.
        host.lifecycle()
            .taking_up()
            .restoring_chat(record.terminal, orphan.source.launch.provider, || {
                reattach(host, record, orphan, true, None, false)
            })
            .map(|()| true)
    });
    match reattached {
        Ok(true) => None,
        Ok(false) => Some(Left::Returning),
        Err(error) => Some(unattached(record, &error)),
    }
}

/// Reattaches the conversation of one helper that an earlier daemon left, or
/// finishes the exit that daemon had begun. Its failure is this conversation's
/// alone. Returns false, changing nothing, when `begin` refuses it.
fn reattach_orphan(
    host: &SharedHost,
    record: &registry::Record,
    proof: &HostSessionProof,
    floor: &crate::upgrade::floor::Ledger,
    preserved: &std::collections::BTreeSet<TerminalId>,
    begin: impl FnOnce(&Orphan) -> bool,
) -> Result<bool, ProtocolError> {
    let orphan = inspect_orphan(host, record, proof)?;
    if !begin(&orphan) {
        return Ok(false);
    }
    let previously_adopted = preserved.contains(&orphan.source.id);
    host.lifecycle()
        .taking_up()
        .restoring_chat(record.terminal, orphan.source.launch.provider, || {
            reattach(host, record, orphan, previously_adopted, Some(floor), true)
        })
        .map(|()| true)
}

/// Which conversation the helper says it has.
fn inspect_orphan(
    host: &SharedHost,
    record: &registry::Record,
    proof: &HostSessionProof,
) -> Result<Orphan, ProtocolError> {
    let taking_up = host.lifecycle().taking_up();
    if Handle::is_remote_record(record) {
        taking_up.inspect_helper(
            Kind::Native,
            record.terminal,
            ACTOR_INSPECTION,
            |answer_by| {
                Handle::inspect_remote_until(record, proof.clone(), answer_by).map(|inspection| {
                    Orphan {
                        source: inspection.source.clone(),
                        confirmed: inspection.state.session_id.clone(),
                        exited: false,
                        inspection: Some(Box::new(inspection)),
                    }
                })
            },
        )
    } else {
        taking_up.inspect_helper(
            Kind::Native,
            record.terminal,
            HOLDER_INSPECTION,
            |answer_by| {
                chat::native_holder::inspect_sources_until(record, proof, &[], answer_by).map(
                    |(recovery, exited)| Orphan {
                        source: recovery.source,
                        confirmed: recovery.confirmed_thread,
                        exited,
                        inspection: None,
                    },
                )
            },
        )
    }
    .inspect(|orphan| {
        // Admission can defer even a helper that has already answered.
        taking_up.note_adoption(
            record.terminal,
            Some(orphan.source.launch.provider),
            Step::RestoreChat,
            Problem::NotFinished,
        );
    })
    .map_err(retryable_unavailable)
}

fn reattach(
    host: &SharedHost,
    record: &registry::Record,
    orphan: Orphan,
    previously_adopted: bool,
    floor: Option<&crate::upgrade::floor::Ledger>,
    reuse_inspection: bool,
) -> Result<(), ProtocolError> {
    if Handle::is_remote_record(record) {
        if match orphan.inspection.as_deref() {
            Some(inspection) => super::retained_actor::finish_interrupted_exit_with_inspection(
                host, record, inspection,
            ),
            None => super::retained_actor::finish_interrupted_exit(host, record),
        }
        .map_err(|error| {
            retryable_unavailable(format!(
                "An interrupted exit could not be finished: {error}"
            ))
        })? {
            return Ok(());
        }
    } else if orphan.exited && finish_exited_codex_orphan(host, record, &orphan.source)? {
        return Ok(());
    }
    let preloaded = Preloaded {
        floor,
        record: Some(record),
        inspection: if reuse_inspection {
            orphan.inspection
        } else {
            None
        },
    };
    restore_with_policy_for_start(
        host,
        0,
        &orphan.source,
        None,
        previously_adopted,
        super::retained_actor::SnapshotDelivery::Discard,
        preloaded,
    )
    .map(|_| ())
}

struct ExitedReleaseGuard<'a> {
    host: &'a SharedHost,
    id: TerminalId,
    released: bool,
}

impl Drop for ExitedReleaseGuard<'_> {
    fn drop(&mut self) {
        let mut state = self.host.lock().unwrap_or_else(|p| p.into_inner());
        state.chat_spawning.remove(&self.id);
        if self.released {
            state.settle_native_adoption(self.id);
        }
        state.inventory_changed();
    }
}

/// Release an authenticated Codex native holder whose provider server has
/// already exited, retaining its close receipt so `prepare_resume` can reopen
/// the conversation from disk instead of looping on `has_native_owner`.
///
/// The caller must already have verified `recovery.recognizes(source)` and
/// captured any exit report before calling, since retiring discovery removes
/// the holder's exit note.
fn release_exited_codex_holder(
    host: &SharedHost,
    record: &registry::Record,
    recovery: &chat::native_holder::Recovery,
    source: &Session,
    proof: &HostSessionProof,
) -> Result<(), String> {
    let directory = registry::directory(Kind::Native)?;
    let socket = registry::socket(&directory, record.terminal);
    let mut holder = match chat::native_holder::adopt_for_close(record, source, proof) {
        Ok(holder) => holder,
        Err(error) => {
            if registry::recovery_candidate(&socket, Kind::Native)?.is_none()
                && chat::native_holder::closed_source_for_owner(source, proof, record, false)?
                    .is_some()
            {
                return Ok(());
            }
            return Err(error);
        }
    };
    // Spare preserves any accepted timed-park settings on Linux, still upgrades
    // to Stop if the provider was force-stopped, and succeeds on macOS even if
    // the provider had forked tools.
    holder.close_retaining_receipt_with(crate::daemon::owned_children::DetachedWork::Spare)?;
    if let Some(pair) = recovery.paired_holder.as_ref() {
        let pair_live = host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .terminals
            .get(&pair.terminal)
            .is_some_and(|current| !current.handle.is_completed());
        if !pair_live
            && let Some(issued) = recovery.source.proof.as_ref()
            && let Ok(role) = registry::OriginalRole::authenticated(pair, issued, proof)
            && crate::terminal::holder::cleanup::proved_released(pair, proof, role.as_ref())
                .unwrap_or(false)
        {
            let _ = chat::native_holder::confirm_pair_closed(source, proof, record, false);
        }
    }
    Ok(())
}

fn finish_exited_codex_orphan(
    host: &SharedHost,
    record: &registry::Record,
    source: &Session,
) -> Result<bool, ProtocolError> {
    let (proof, mut guard) = {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state.shutting_down()
            || state.chats.contains_key(&source.id)
            || state.chat_spawning.contains_key(&source.id)
            || state.chat_handoffs.contains_key(&source.id)
            || state.native_closing.contains_key(&source.id)
        {
            return Err(retryable_unavailable(
                "Exited Codex holder cleanup is unavailable while another transition is pending",
            ));
        }
        state.chat_spawning.insert(source.id, source.clone());
        state.inventory_changed();
        (
            state.proof().clone(),
            ExitedReleaseGuard {
                host,
                id: source.id,
                released: false,
            },
        )
    };
    let directory = registry::directory(Kind::Native).map_err(retryable_unavailable)?;
    let socket = registry::socket(&directory, record.terminal);
    match registry::recovery_candidate(&socket, Kind::Native).map_err(retryable_unavailable)? {
        None => {
            guard.released = true;
            return Ok(true);
        }
        Some(current) if current != *record => return Ok(false),
        Some(_) => {}
    }
    let (recovery, exited) =
        chat::native_holder::inspect_sources(record, &proof, std::slice::from_ref(source))
            .map_err(retryable_unavailable)?;
    if !exited {
        return Ok(false);
    }
    if !recovery.recognizes(source) {
        return Err(error(
            "Native holder does not recognize this exact issued descriptor",
        ));
    }
    let report = chat::native_holder::exit_status_report(record, recovery.server_process.as_ref());
    release_exited_codex_holder(host, record, &recovery, source, &proof)
        .map_err(retryable_unavailable)?;
    guard.released = true;
    tracing::info!(
        session = %record.terminal,
        %report,
        "released orphaned Codex holder whose provider had already exited"
    );
    Ok(true)
}

/// Release a dead-server Codex holder owned by `source` before `prepare_resume`
/// checks `has_native_owner`, so a pane whose app-server exited while the
/// daemon was down can immediately resume from disk without requiring an
/// explicit close.
pub(super) fn release_exited_codex_owner_for_start(
    host: &SharedHost,
    source: &Session,
) -> Result<(), SetupError> {
    if source.launch.provider != Provider::Codex {
        return Ok(());
    }
    let directory = registry::directory(Kind::Native).map_err(SetupError::Unavailable)?;
    let socket = registry::socket(&directory, source.id);
    let Some(record) =
        registry::recovery_candidate(&socket, Kind::Native).map_err(SetupError::Unavailable)?
    else {
        return Ok(());
    };
    if Handle::is_remote_record(&record) {
        return Ok(());
    }
    let (proof, mut guard) = {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state.shutting_down()
            || state.chats.contains_key(&source.id)
            || state.chat_spawning.contains_key(&source.id)
            || state.chat_handoffs.contains_key(&source.id)
            || state.native_closing.contains_key(&source.id)
        {
            return Ok(());
        }
        state.chat_spawning.insert(source.id, source.clone());
        state.inventory_changed();
        (
            state.proof().clone(),
            ExitedReleaseGuard {
                host,
                id: source.id,
                released: false,
            },
        )
    };
    if registry::recovery_candidate(&socket, Kind::Native)
        .map_err(SetupError::Unavailable)?
        .as_ref()
        != Some(&record)
    {
        return Ok(());
    }
    let Ok((recovery, exited)) =
        chat::native_holder::inspect_sources(&record, &proof, std::slice::from_ref(source))
    else {
        return Ok(());
    };
    if !exited || !recovery.recognizes(source) {
        return Ok(());
    }
    let report = chat::native_holder::exit_status_report(&record, recovery.server_process.as_ref());
    release_exited_codex_holder(host, &record, &recovery, source, &proof)
        .map_err(SetupError::Unavailable)?;
    guard.released = true;
    tracing::info!(
        session = %source.id,
        %report,
        "released exited Codex native holder before preparing resume"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_conversation_begins_once_by_either_of_its_names() {
        let orphan = |launched: Option<&str>, confirmed: Option<&str>| {
            let mut source = crate::chat::fresh_session(
                Provider::Codex,
                TerminalId::new(),
                "/var/tmp".into(),
                &crate::account::Account::system(Provider::Codex),
            )
            .unwrap();
            source.launch.session_id = launched.map(Into::into);
            Orphan {
                source,
                confirmed: confirmed.map(Into::into),
                exited: false,
                inspection: None,
            }
        };
        let begun = Begun::default();
        // Started under the daemon that left, so only its provider names it.
        assert!(begun.first(&orphan(None, Some("one"))));
        assert!(!begun.first(&orphan(Some("one"), Some("one"))));
        assert!(begun.first(&orphan(Some("another"), Some("cleared since"))));
        assert!(!begun.first(&orphan(None, Some("another"))));
        assert!(!begun.first(&orphan(Some("cleared since"), None)));
        // Nothing would tell these apart after the others either.
        assert!(begun.first(&orphan(None, None)));
        assert!(begun.first(&orphan(None, None)));
        let mut elsewhere = orphan(Some("one"), None);
        elsewhere.source.launch.provider = Provider::Claude;
        assert!(begun.first(&elsewhere));
    }

    #[test]
    fn adoption_diagnostics_are_bounded_exact_and_retired() {
        let source = crate::chat::fresh_session(
            Provider::Codex,
            TerminalId::new(),
            "/var/tmp".into(),
            &crate::account::Account::system(Provider::Codex),
        )
        .unwrap();
        let mut failures = AdoptionFailures::default();
        let key = AdoptionFailures::source_key(&source).unwrap();
        failures.remember(source.id, vec![key], &"é".repeat(4096));
        assert_eq!(
            failures.get(&source).unwrap().len(),
            AdoptionFailures::MESSAGE_BYTES
        );
        let mut altered = source.clone();
        altered.launch.recipe.arguments.push("--different".into());
        assert!(failures.get(&altered).is_none());
        failures.remember(source.id, vec![key], "latest provider refusal");
        assert_eq!(failures.0.len(), 1);
        assert_eq!(failures.get(&source), Some("latest provider refusal"));
        for _ in 0..AdoptionFailures::LIMIT {
            failures.remember(TerminalId::new(), vec![], "unavailable");
        }
        assert_eq!(failures.0.len(), AdoptionFailures::LIMIT);
        assert!(
            failures.get(&source).is_none(),
            "oldest diagnostic is evicted"
        );
        failures.remember(source.id, vec![key], "reattachment failed");
        failures.clear(source.id);
        assert!(
            failures.get(&source).is_none(),
            "successful restore/cleanup clears the refusal"
        );
    }

    #[test]
    fn crash_adoption_preserves_unnamed_aliases_for_a_later_planned_upgrade() {
        use crate::{
            chat::{Launch, NativeContinuity, OwnedCodexListener},
            model::{BootId, HostIncarnation, HostSessionId, LaunchRecipe, TerminalId},
            upgrade::handoff::{Chat, Checkpoint},
        };
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new("original"),
            host_incarnation: HostIncarnation::new("original-incarnation"),
            boot_id: BootId::new("same-boot"),
        };
        let id = TerminalId::new();
        let socket = std::path::PathBuf::from(format!("/var/tmp/cagents-codex-{id}/control.sock"));
        let unnamed = Session {
            id,
            launch: Launch {
                provider: crate::agent::Provider::Codex,
                recipe: LaunchRecipe {
                    program: "codex".into(),
                    arguments: vec!["--remote".into(), format!("unix://{}", socket.display())],
                    working_directory: "/var/tmp".into(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                session_id: None,
                draft_model: None,
            },
            proof: Some(proof.clone()),
            terminal: None,
            owned_codex_listener: Some(OwnedCodexListener {
                socket,
                allocator: proof,
            }),
            native_continuity: NativeContinuity::ReconnectOnly,
        };
        let mut confirmed = unnamed.clone();
        confirmed.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        confirmed.native_continuity = NativeContinuity::Durable {
            provider_version: "0.157.1".into(),
        };
        chat::protocol::align_resume_identity(&mut confirmed.launch).unwrap();
        let mut successor = confirmed.clone();
        successor.proof.as_mut().unwrap().host_incarnation = HostIncarnation::new("successor");
        let sources = vec![unnamed.clone(), confirmed.clone(), successor.clone()];
        let previous_sources = retained_upgrade_sources(sources, &successor);
        assert_eq!(previous_sources.len(), 2);
        assert_eq!(
            previous_sources[0].source, unnamed,
            "issued descriptors stay immutable"
        );
        assert_eq!(previous_sources[1].source, confirmed);
        let checkpoint = Checkpoint::new(
            successor.proof.clone().unwrap(),
            Vec::new(),
            Vec::new(),
            vec![Chat {
                launch: successor.launch.clone(),
                source: successor,
                previous_sources,
            }],
        );
        checkpoint.validate().unwrap();
        let mut wrong_thread = checkpoint.clone();
        wrong_thread.chats[0].previous_sources[0].launch.session_id =
            Some(uuid::Uuid::new_v4().to_string());
        assert!(wrong_thread.validate().is_err());
        let mut wrong_alias_thread = checkpoint.clone();
        wrong_alias_thread.chats[0].previous_sources[1]
            .source
            .launch
            .session_id = Some(uuid::Uuid::new_v4().to_string());
        assert!(wrong_alias_thread.validate().is_err());
        let mut old_boot = checkpoint.clone();
        old_boot.chats[0].previous_sources[0]
            .source
            .proof
            .as_mut()
            .unwrap()
            .boot_id = BootId::new("different-boot");
        assert!(old_boot.validate().is_err());
        let mut duplicate = checkpoint.clone();
        let alias = duplicate.chats[0].previous_sources[0].clone();
        duplicate.chats[0].previous_sources.push(alias);
        assert!(duplicate.validate().is_err());
        let mut ordinary = checkpoint;
        ordinary.chats[0].source.native_continuity = NativeContinuity::ReconnectOnly;
        assert!(
            ordinary.validate().is_err(),
            "ordinary relaunches still require distinct daemon proofs"
        );
    }

    #[test]
    fn adopted_attention_reconciliation_publishes_pending_request_and_clears_idle_waiting() {
        use crate::{
            agent::ActivityState,
            agent_execution::{
                Destination, HostedSession, Origin, Spec, Submit, Surface, Target as ExecTarget,
            },
            model::{BootId, HostIncarnation, HostSessionId},
            notifications::{Content, Evidence, Kind, RequestType, Target},
            workspace_model::ModelEdit,
        };
        let root = crate::fixture_tempdir().unwrap();
        let boot = BootId::new("same-boot");
        let server = registry::Process {
            pid: 4242,
            start: 987_654,
        };
        let identity = AdoptedAttentionIdentity {
            boot: &boot,
            server: &server,
            thread: Some("thread-adopted"),
        };
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new("adopted-attention"),
            host_incarnation: HostIncarnation::new("current"),
            boot_id: boot.clone(),
        };
        let mut state = HostState::new(proof);
        state.install_model(
            crate::host::model::Registry::at(&root.path().join("registry.sqlite3")).unwrap(),
        );
        let host = Arc::new(HostLock::new(state));
        let (notifications, mut bridge) = crate::host::notifications::JournalTestBridge::new(
            &root.path().join("attention.sqlite3"),
        )
        .unwrap();
        host.services()
            .set_notifications(Some(notifications.clone()));

        let insert_chat = |host: &SharedHost, source: &Session, handle: Handle| -> uuid::Uuid {
            let instance = uuid::Uuid::new_v4();
            let stream = crate::host::chat::presentation::ChatStream::shared(
                handle,
                instance,
                source,
                BTreeMap::new(),
                BTreeMap::new(),
            );
            host.lock().unwrap().chats.insert(
                source.id,
                Record {
                    console_recipe: None,
                    paired_terminal: None,
                    source_process: None,
                    stream,
                    completion_observed: false,
                },
            );
            instance
        };

        // 1. An adopted chat carrying a live approval request publishes a
        // Waiting notice with a deterministic request key and deduplicates.
        let waiting_source = crate::chat::fresh_session(
            Provider::Codex,
            TerminalId::new(),
            root.path().to_path_buf(),
            &crate::account::Account::system(Provider::Codex),
        )
        .unwrap();
        let request = crate::chat::Request {
            kind: crate::chat::RequestKind::Approval,
            id: "codex-req-1".into(),
            title: "Approve command".into(),
            description: "echo check".into(),
            fields: Vec::new(),
            actions: Vec::new(),
            subject: None,
        };
        let waiting_instance = insert_chat(
            &host,
            &waiting_source,
            Handle::fixture_asking_remote(vec![request.clone()]),
        );
        reconcile_adopted_attention(
            &host,
            waiting_source.id,
            waiting_instance,
            automation_owns_attention(&host, waiting_source.id),
            &identity,
        );
        assert!(!bridge.waiting_clear_pending(waiting_source.id));
        let recorded = bridge.flush_direct_events().unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].event.target, Target::Session(waiting_source.id));
        assert_eq!(recorded[0].event.evidence.kind, Kind::Waiting);
        assert_eq!(
            recorded[0].event.evidence.key,
            format!("adopted-waiting:{}", request.id)
        );
        let content = recorded[0].event.content.as_ref().unwrap();
        assert_eq!(content.request, Some(RequestType::Approval));
        assert!(content.preview.contains("echo check"));

        // Reconciling the same pending request again does not duplicate or
        // resurrect an already-acknowledged notice.
        bridge.acknowledge(recorded[0].id).unwrap();
        reconcile_adopted_attention(
            &host,
            waiting_source.id,
            waiting_instance,
            automation_owns_attention(&host, waiting_source.id),
            &identity,
        );
        assert!(bridge.flush_direct_events().unwrap().is_empty());

        // 2. Status-only waiting (no Request object) uses a durable server
        // identity key so a second adoption with a new execution_instance does
        // not resurrect an already-acknowledged notice.
        let status_source = crate::chat::fresh_session(
            Provider::Codex,
            TerminalId::new(),
            root.path().to_path_buf(),
            &crate::account::Account::system(Provider::Codex),
        )
        .unwrap();
        let first_status_instance =
            insert_chat(&host, &status_source, Handle::fixture_waiting_remote());
        reconcile_adopted_attention(
            &host,
            status_source.id,
            first_status_instance,
            false,
            &identity,
        );
        let recorded = bridge.flush_direct_events().unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(
            recorded[0].event.evidence.key,
            "adopted-waiting:status:same-boot:4242:987654:thread-adopted:Waiting"
        );
        bridge.acknowledge(recorded[0].id).unwrap();

        let second_status_instance =
            insert_chat(&host, &status_source, Handle::fixture_waiting_remote());
        assert_ne!(second_status_instance, first_status_instance);
        reconcile_adopted_attention(
            &host,
            status_source.id,
            second_status_instance,
            false,
            &identity,
        );
        assert!(bridge.flush_direct_events().unwrap().is_empty());
        assert!(
            bridge
                .list()
                .unwrap()
                .iter()
                .find(|notice| notice.event.target == Target::Session(status_source.id))
                .unwrap()
                .acknowledged
        );

        // 3. A live callback that already handled attention or settling
        // activity marks `attention_observed` so post-adoption reconciliation
        // does not duplicate or overwrite it, while a non-settling Waiting/
        // Approval activity callback alone does not suppress reconciliation.
        let live_source = crate::chat::fresh_session(
            Provider::Codex,
            TerminalId::new(),
            root.path().to_path_buf(),
            &crate::account::Account::system(Provider::Codex),
        )
        .unwrap();
        let live_instance = insert_chat(
            &host,
            &live_source,
            Handle::fixture_asking_remote(vec![request.clone()]),
        );
        changed_owned(
            &Arc::downgrade(&host),
            live_source.id,
            live_instance,
            Update::AttentionContext {
                evidence: Evidence {
                    key: "live-turn:waiting:5".into(),
                    kind: Kind::Waiting,
                },
                content: Some(Content {
                    conversation: "Live chat".into(),
                    preview: "Live prompt".into(),
                    request: Some(RequestType::Approval),
                }),
            },
        );
        assert!(
            host.chat_presentation()
                .stream(live_source.id)
                .unwrap()
                .lock()
                .attention_observed
        );
        reconcile_adopted_attention(&host, live_source.id, live_instance, false, &identity);
        let recorded = bridge.flush_direct_events().unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].event.evidence.key, "live-turn:waiting:5");
        assert_eq!(
            recorded[0].event.content.as_ref().unwrap().preview,
            "Live prompt"
        );

        let split_source = crate::chat::fresh_session(
            Provider::Codex,
            TerminalId::new(),
            root.path().to_path_buf(),
            &crate::account::Account::system(Provider::Codex),
        )
        .unwrap();
        let split_instance = insert_chat(
            &host,
            &split_source,
            Handle::fixture_asking_remote(vec![request.clone()]),
        );
        changed_owned(
            &Arc::downgrade(&host),
            split_source.id,
            split_instance,
            Update::Activity {
                state: ActivityState::Approval,
                generation: 2,
                background: None,
            },
        );
        assert!(
            !host
                .chat_presentation()
                .stream(split_source.id)
                .unwrap()
                .lock()
                .attention_observed
        );
        reconcile_adopted_attention(&host, split_source.id, split_instance, false, &identity);
        let recorded = bridge.flush_direct_events().unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(
            recorded[0].event.evidence.key,
            format!("adopted-waiting:{}", request.id)
        );
        changed_owned(
            &Arc::downgrade(&host),
            split_source.id,
            split_instance,
            Update::Activity {
                state: ActivityState::Working,
                generation: 3,
                background: None,
            },
        );
        assert!(
            host.chat_presentation()
                .stream(split_source.id)
                .unwrap()
                .lock()
                .attention_observed
        );
        bridge.flush_waiting_clears().unwrap();

        // 4. An automation-owned session publishes no session-scoped Waiting notice.
        let automation_source = crate::chat::fresh_session(
            Provider::Codex,
            TerminalId::new(),
            root.path().to_path_buf(),
            &crate::account::Account::system(Provider::Codex),
        )
        .unwrap();
        {
            let registry = crate::host::agent_execution::registry(&host).unwrap();
            let mut registry = registry.lock().unwrap();
            registry
                .apply(&ModelEdit::OpenProject {
                    repository: root.path().to_path_buf(),
                    name: "Fixture".into(),
                    kind: crate::model::ProjectKind::Folder,
                })
                .unwrap();
            let accepted = registry
                .submit_agent(
                    &Origin::Automation {
                        id: uuid::Uuid::new_v4(),
                    },
                    &Submit {
                        name: None,
                        destination: Destination::New(Spec {
                            provider: Provider::Codex,
                            account: None,
                            target: ExecTarget {
                                repository: root.path().to_path_buf(),
                                directory: root.path().to_path_buf(),
                                placement: None,
                            },
                            surface: Surface::Chat,
                            model: None,
                            permission_mode: None,
                            reasoning_effort: None,
                        }),
                        prompt: "Run scheduled check".into(),
                        idempotency_key: "automation-adopted-waiting".into(),
                    },
                    1,
                )
                .unwrap();
            registry
                .bind_agent(
                    accepted.agent.id,
                    None,
                    HostedSession::Chat(automation_source.clone()),
                )
                .unwrap();
        }
        let automation_instance = insert_chat(
            &host,
            &automation_source,
            Handle::fixture_asking_remote(vec![request]),
        );
        assert!(automation_owns_attention(&host, automation_source.id));
        reconcile_adopted_attention(
            &host,
            automation_source.id,
            automation_instance,
            automation_owns_attention(&host, automation_source.id),
            &identity,
        );
        assert!(bridge.flush_direct_events().unwrap().is_empty());

        // 5. An adopted Idle chat clears a pre-crash provider Waiting notice
        // while preserving an unrelated Succeeded notice and any undecided
        // `saved-request:` Waiting notice.
        let idle_source = crate::chat::fresh_session(
            Provider::Codex,
            TerminalId::new(),
            root.path().to_path_buf(),
            &crate::account::Account::system(Provider::Codex),
        )
        .unwrap();
        let finished_source = crate::chat::fresh_session(
            Provider::Codex,
            TerminalId::new(),
            root.path().to_path_buf(),
            &crate::account::Account::system(Provider::Codex),
        )
        .unwrap();
        let saved_request_source = crate::chat::fresh_session(
            Provider::Codex,
            TerminalId::new(),
            root.path().to_path_buf(),
            &crate::account::Account::system(Provider::Codex),
        )
        .unwrap();
        notifications.record(crate::notifications::Event::session(
            idle_source.id,
            Provider::Codex,
            root.path().to_path_buf(),
            Evidence {
                key: "pre-crash-turn:waiting:2".into(),
                kind: Kind::Waiting,
            },
        ));
        notifications.record(crate::notifications::Event::session(
            finished_source.id,
            Provider::Codex,
            root.path().to_path_buf(),
            Evidence {
                key: "pre-crash-turn:done".into(),
                kind: Kind::Succeeded,
            },
        ));
        notifications.record(crate::notifications::Event::session(
            saved_request_source.id,
            Provider::Codex,
            root.path().to_path_buf(),
            Evidence {
                key: format!("saved-request:{}", uuid::Uuid::new_v4()),
                kind: Kind::Waiting,
            },
        ));
        assert_eq!(bridge.flush_direct_events().unwrap().len(), 3);

        let (idle_handle, _) = Handle::fixture_remote_attachment_pair();
        let idle_instance = insert_chat(&host, &idle_source, idle_handle.clone());
        reconcile_adopted_attention(&host, idle_source.id, idle_instance, false, &identity);
        assert!(bridge.waiting_clear_pending(idle_source.id));
        let finished_instance = insert_chat(&host, &finished_source, idle_handle.clone());
        reconcile_adopted_attention(
            &host,
            finished_source.id,
            finished_instance,
            false,
            &identity,
        );
        let saved_request_instance = insert_chat(&host, &saved_request_source, idle_handle);
        reconcile_adopted_attention(
            &host,
            saved_request_source.id,
            saved_request_instance,
            false,
            &identity,
        );
        bridge.flush_waiting_clears().unwrap();

        let notices = bridge.list().unwrap();
        assert!(
            notices
                .iter()
                .find(|notice| notice.event.target == Target::Session(idle_source.id))
                .unwrap()
                .acknowledged
        );
        assert!(
            !notices
                .iter()
                .find(|notice| notice.event.target == Target::Session(finished_source.id))
                .unwrap()
                .acknowledged
        );
        assert!(
            !notices
                .iter()
                .find(|notice| notice.event.target == Target::Session(saved_request_source.id))
                .unwrap()
                .acknowledged
        );

        // 6. An exited/disconnected handle (Unknown activity) does not clear
        // a Waiting notice.
        let unknown_source = crate::chat::fresh_session(
            Provider::Codex,
            TerminalId::new(),
            root.path().to_path_buf(),
            &crate::account::Account::system(Provider::Codex),
        )
        .unwrap();
        notifications.record(crate::notifications::Event::session(
            unknown_source.id,
            Provider::Codex,
            root.path().to_path_buf(),
            Evidence {
                key: "pre-crash-turn:waiting:9".into(),
                kind: Kind::Waiting,
            },
        ));
        assert_eq!(bridge.flush_direct_events().unwrap().len(), 1);
        let unknown_instance = insert_chat(&host, &unknown_source, Handle::fixture_ended_remote());
        reconcile_adopted_attention(&host, unknown_source.id, unknown_instance, false, &identity);
        assert!(!bridge.waiting_clear_pending(unknown_source.id));

        // 7. Reverse-interleaving race: if `reconcile_adopted_attention`
        // acquires `stream_arc.lock()` and records `Waiting` at generation G
        // before an in-flight `Update::AttentionContext` for generation <= G
        // finishes its ownership lookup, that duplicate callback is skipped,
        // while a later prompt at generation G + 1 still publishes normally.
        let race_source = crate::chat::fresh_session(
            Provider::Codex,
            TerminalId::new(),
            root.path().to_path_buf(),
            &crate::account::Account::system(Provider::Codex),
        )
        .unwrap();
        let race_request = crate::chat::Request {
            kind: crate::chat::RequestKind::Approval,
            id: "codex-req-race".into(),
            title: "Approve command".into(),
            description: "echo race".into(),
            fields: Vec::new(),
            actions: Vec::new(),
            subject: None,
        };
        let race_handle = Handle::fixture_asking_remote(vec![race_request.clone()]);
        let (_, _, _, reconciled_gen) = race_handle.attention_state();
        let race_instance = insert_chat(&host, &race_source, race_handle);
        reconcile_adopted_attention(&host, race_source.id, race_instance, false, &identity);
        assert_eq!(
            host.chat_presentation()
                .stream(race_source.id)
                .unwrap()
                .lock()
                .reconciled_waiting_generation,
            Some(reconciled_gen)
        );

        // In-flight live callback for the same generation `reconciled_gen`
        // must be skipped (neither overwriting the queued adopted notice nor
        // emitting a second notice after flush).
        let in_flight = || Update::AttentionContext {
            evidence: Evidence {
                key: format!("in-flight-turn:waiting:{reconciled_gen}"),
                kind: Kind::Waiting,
            },
            content: Some(Content {
                conversation: "Race chat".into(),
                preview: "Stale duplicate".into(),
                request: Some(RequestType::Approval),
            }),
        };
        changed_owned(
            &Arc::downgrade(&host),
            race_source.id,
            race_instance,
            in_flight(),
        );
        assert!(
            host.chat_presentation()
                .stream(race_source.id)
                .unwrap()
                .lock()
                .attention_observed
        );
        let recorded = bridge.flush_direct_events().unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(
            recorded[0].event.evidence.key,
            format!("adopted-waiting:{}", race_request.id)
        );
        assert!(
            recorded[0]
                .event
                .content
                .as_ref()
                .unwrap()
                .preview
                .contains("echo race")
        );
        changed_owned(
            &Arc::downgrade(&host),
            race_source.id,
            race_instance,
            in_flight(),
        );
        assert!(bridge.flush_direct_events().unwrap().is_empty());

        // A genuinely newer prompt at `reconciled_gen + 1` still publishes.
        let next_gen = reconciled_gen + 1;
        changed_owned(
            &Arc::downgrade(&host),
            race_source.id,
            race_instance,
            Update::AttentionContext {
                evidence: Evidence {
                    key: format!("next-turn:waiting:{next_gen}"),
                    kind: Kind::Waiting,
                },
                content: Some(Content {
                    conversation: "Race chat".into(),
                    preview: "Next prompt".into(),
                    request: Some(RequestType::Approval),
                }),
            },
        );
        let later = bridge.flush_direct_events().unwrap();
        assert_eq!(later.len(), 1);
        assert_eq!(
            later[0].event.evidence.key,
            format!("next-turn:waiting:{next_gen}")
        );
        assert_eq!(
            later[0].event.content.as_ref().unwrap().preview,
            "Next prompt"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn dead_server_codex_holder_is_released_and_prepare_resume_succeeds() {
        use crate::{
            chat::{Launch, NativeContinuity, OwnedCodexListener},
            model::{HostIncarnation, HostSessionId, LaunchRecipe},
        };
        use std::{
            io::Write,
            os::unix::{ffi::OsStrExt, fs::OpenOptionsExt},
        };

        const STAGE: &str = "CAGENTS_NATIVE_DEAD_SERVER_CODEX_RESUME_TEST";
        if std::env::var_os(STAGE).is_none() {
            let root = crate::fixture_tempdir().unwrap();
            let name = thread::current().name().unwrap().to_owned();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &name, "--nocapture"])
                .env(STAGE, "1")
                .env("XDG_RUNTIME_DIR", root.path())
                .env("XDG_DATA_HOME", root.path().join("data"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "stdout={}\nstderr={}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let workspace = crate::fixture_tempdir().unwrap();
        let boot = crate::daemon::read_boot_id().unwrap();
        let original_proof = HostSessionProof {
            host_session_id: HostSessionId::new("dead-codex-holder"),
            host_incarnation: HostIncarnation::new("original"),
            boot_id: boot,
        };
        let successor_proof = HostSessionProof {
            host_incarnation: HostIncarnation::new("successor"),
            ..original_proof.clone()
        };
        let paths = crate::daemon::RuntimePaths::discover().unwrap();
        let original_lease = crate::daemon::HostLease::acquire(&paths, &original_proof).unwrap();

        #[derive(Default)]
        struct Cleanup(Vec<registry::Record>);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                for record in &self.0 {
                    for process in [&record.holder, &record.root] {
                        if process.is_current() {
                            unsafe { libc::kill(process.pid, libc::SIGKILL) };
                        }
                    }
                }
            }
        }
        let mut cleanup = Cleanup::default();

        let mut spawn_dead_server = |script: &str| -> (Session, registry::Record) {
            let id = TerminalId::new();
            let socket = workspace
                .path()
                .join(format!("cagents-codex-{id}/control.sock"));
            let fifo = workspace.path().join(format!("finish-{id}"));
            let fifo_cstr = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(fifo_cstr.as_ptr(), 0o600) }, 0);

            let mut source = Session {
                id,
                launch: Launch {
                    provider: Provider::Codex,
                    recipe: LaunchRecipe {
                        program: "codex".into(),
                        arguments: vec!["--remote".into(), format!("unix://{}", socket.display())],
                        working_directory: workspace.path().to_path_buf(),
                        environment: Default::default(),
                        unset_environment: Default::default(),
                    },
                    session_id: None,
                    draft_model: None,
                },
                proof: Some(original_proof.clone()),
                terminal: None,
                owned_codex_listener: Some(OwnedCodexListener {
                    socket: socket.clone(),
                    allocator: original_proof.clone(),
                }),
                native_continuity: NativeContinuity::ReconnectOnly,
            };
            let context = Arc::new(chat::protocol::ExecutionContext::new(Some(Arc::new(
                std::fs::File::open(workspace.path()).unwrap(),
            ))));
            let spec = chat::protocol::ProcessSpec {
                stdout_noise: None,
                followed: false,
                execution: Some(context.clone()),
                messages: None,
                transport: chat::protocol::TransportSpec::OwnedUnixWebSocket { socket },
                program: "/bin/sh".into(),
                arguments: vec![
                    "-c".into(),
                    script.into(),
                    "fixture".into(),
                    fifo.to_string_lossy().into_owned(),
                ],
                working_directory: workspace.path().to_path_buf(),
                environment: Default::default(),
                unset_environment: Default::default(),
            };
            let mut holder = chat::native_holder::spawn(
                spec,
                source.clone(),
                chat::native_holder::ProjectLimits::Nothing,
            )
            .unwrap();
            context.installed();
            let record = registry::evidence(
                &registry::socket(&registry::directory(Kind::Native).unwrap(), id),
                Kind::Native,
            )
            .unwrap()
            .unwrap();
            cleanup.0.push(record.clone());

            let thread_id = uuid::Uuid::new_v4().to_string();
            let identity = chat::protocol::ServerIdentity {
                user_agent: "cagents/0.157.1 (Linux)".into(),
                canonical_home: workspace.path().join("codex-home"),
                reported_home: workspace.path().join("codex-home").display().to_string(),
            };
            holder
                .confirm(thread_id.clone(), identity, record.root.clone())
                .unwrap();
            source.launch.session_id = Some(thread_id);
            source.native_continuity = NativeContinuity::Durable {
                provider_version: "0.157.1".into(),
            };
            chat::protocol::align_resume_identity(&mut source.launch).unwrap();
            let _detached = holder.preserve();

            let deadline = Instant::now() + Duration::from_secs(10);
            let mut writer = loop {
                match std::fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
                    .open(&fifo)
                {
                    Ok(writer) => break writer,
                    Err(error) if error.raw_os_error() == Some(libc::ENXIO) => {
                        assert!(Instant::now() < deadline, "provider did not open fifo");
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("{error}"),
                }
            };
            writer.write_all(b"finish\n").unwrap();
            drop(writer);
            while !chat::native_holder::inspect(&record, &original_proof)
                .unwrap()
                .1
            {
                assert!(Instant::now() < deadline, "holder never reported exited");
                thread::sleep(Duration::from_millis(10));
            }
            assert!(
                record.root.is_current(),
                "dead server should stay unreaped under its holder until released"
            );
            (source, record)
        };

        let (resume_source, resume_record) = spawn_dead_server("read line < \"$1\"");
        let (diag_source, diag_record) =
            spawn_dead_server("echo dead-server-stderr >&2; read line < \"$1\"; exit 7");
        let (orphan_source, orphan_record) = spawn_dead_server("read line < \"$1\"");

        drop(original_lease);
        let _successor_lease = crate::daemon::HostLease::acquire(&paths, &successor_proof).unwrap();
        let mut state = HostState::new(successor_proof.clone());
        state.enable_holder_recovery();
        state.register_client(0);
        state.install_model(
            crate::host::model::Registry::at(&workspace.path().join("model.sqlite3")).unwrap(),
        );
        let host = Arc::new(HostLock::new(state));

        // 1. Direct prepare_resume releases the dead-server holder and returns
        // a fresh successor descriptor instead of looping on has_native_owner.
        assert!(has_native_owner(&resume_source).unwrap());
        let resumed = prepare_resume(&host, resume_source.clone(), None, None, false).unwrap();
        assert_ne!(resumed.id, resume_source.id);
        assert_eq!(resumed.launch.session_id, resume_source.launch.session_id);
        assert!(!has_native_owner(&resume_source).unwrap());
        assert_eq!(
            chat::native_holder::closed_source(&resume_source, &successor_proof).unwrap(),
            Some((resume_record.clone(), true))
        );
        assert!(resume_record.holder.reaped());
        assert!(resume_record.root.reaped());

        // 2. Direct restore_for_start preserves the full exit diagnostic while
        // releasing the dead-server holder so a follow-up prepare_resume works.
        assert!(has_native_owner(&diag_source).unwrap());
        let refusal = restore_for_start(&host, 1, &diag_source).unwrap_err();
        assert!(
            refusal
                .message
                .contains("Provider exited with exit status: 7"),
            "unexpected refusal: {}",
            refusal.message
        );
        assert!(
            refusal.message.contains("dead-server-stderr"),
            "stderr diagnostic was lost: {}",
            refusal.message
        );
        assert!(!has_native_owner(&diag_source).unwrap());
        assert_eq!(
            chat::native_holder::closed_source(&diag_source, &successor_proof).unwrap(),
            Some((diag_record.clone(), true))
        );
        assert!(diag_record.holder.reaped());
        assert!(diag_record.root.reaped());
        let resumed_diag = prepare_resume(&host, diag_source.clone(), None, None, false).unwrap();
        assert_ne!(resumed_diag.id, diag_source.id);

        // 3. Startup orphan recovery releases dead-server Codex holders cleanly
        // so prepare_resume succeeds immediately afterward.
        assert!(has_native_owner(&orphan_source).unwrap());
        restore_orphaned_native(&host, &[]).unwrap();
        assert!(!has_native_owner(&orphan_source).unwrap());
        assert_eq!(
            chat::native_holder::closed_source(&orphan_source, &successor_proof).unwrap(),
            Some((orphan_record.clone(), true))
        );
        assert!(host.lock().unwrap().native_adoption_failures.is_empty());
        assert!(orphan_record.holder.reaped());
        assert!(orphan_record.root.reaped());
        let resumed_orphan =
            prepare_resume(&host, orphan_source.clone(), None, None, false).unwrap();
        assert_ne!(resumed_orphan.id, orphan_source.id);
    }
}
