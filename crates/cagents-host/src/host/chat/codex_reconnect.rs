use super::*;
use crate::agent_execution::{Agent, HostedSession};
use crate::chat::native_holder::CodexParkedProof;
use crate::chat::protocol::{ExecutionContext, LaunchOutcome};
use crate::host::{
    agent_execution::{self, SharedRegistry},
    model::Registry,
};
use crate::model::AgentId;
use crate::terminal_ipc::PaneResumeOrigin;
use crate::upgrade::handoff::ChatSource;

pub(super) fn binding(
    host: &SharedHost,
    id: TerminalId,
) -> Result<Option<(SharedRegistry, Agent)>, ProtocolError> {
    let Ok(registry) = agent_execution::registry(host) else {
        return Ok(None);
    };
    let agent = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .agent_for_session(id)
        .map_err(retryable_unavailable)?;
    Ok(agent.map(|agent| (registry, agent)))
}

pub(super) fn require_current_binding(
    host: &SharedHost,
    client: ClientId,
    session: &Session,
) -> Result<(), ProtocolError> {
    if let Some((_, agent)) = binding(host, session.id)?
        && let Some(HostedSession::Chat(bound)) = agent.session
        && bound.launch.provider == Provider::Codex
    {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if bound.proof.as_ref() != Some(state.proof()) {
            return Err(upgrade_resolution::restart_refusal(&state, client, session)
                .unwrap_or_else(|| {
                    retryable_unavailable("Reconnect through the agent's saved conversation")
                }));
        }
    }
    Ok(())
}

fn matches_saved_chat(
    agent: &Agent,
    previous: &Session,
    source: &Session,
    live: &HostSessionProof,
) -> bool {
    !agent.closed
        && agent.console.is_none()
        && previous.terminal.is_none()
        && !previous.native_continuity.retains_provider()
        && previous.owns_codex_listener()
        && previous
            .launch
            .session_id
            .as_deref()
            .is_some_and(|id| !id.is_empty())
        && previous
            .proof
            .as_ref()
            .is_some_and(|saved| saved.is_complete() && saved != live)
        && (source == previous || chat::is_confirmed_identity_update(source, previous))
}

/// A missing holder for an exact managed chat leaves the saved thread
/// available for an explicit reopen. Launch still needs ordinary admission.
pub(in crate::host) fn can_reopen_saved_chat(host: &SharedHost, source: &Session) -> bool {
    if source.launch.provider != Provider::Codex || source.launch.session_id.is_none() {
        return false;
    }
    let proof = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state.chats.contains_key(&source.id)
            || state.chat_spawning.contains_key(&source.id)
            || state.chat_handoffs.contains_key(&source.id)
            || state.native_closing.contains_key(&source.id)
        {
            return false;
        }
        state.proof().clone()
    };
    if source.native_continuity.retains_provider() {
        let bound = match binding(host, source.id) {
            Ok(Some((_, agent))) => matches!(&agent.session, Some(HostedSession::Chat(bound))
                if !agent.closed && agent.console.is_none() && bound == source),
            // Its pane is what reopens a chat without an agent.
            Ok(None) => crate::host::workspace::writer(host).is_ok_and(|store| {
                store
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .chat_pane_descriptor(source.id)
                    .is_ok_and(|pane| pane.as_ref() == Some(source))
            }),
            Err(_) => false,
        };
        // Last, as proving an end reads every process.
        return bound && matches!(stopped(host, source, &proof), Ok(Some(_)));
    }
    let Ok(Some((_, agent))) = binding(host, source.id) else {
        return false;
    };
    matches!(&agent.session, Some(HostedSession::Chat(previous))
        if matches_saved_chat(&agent, previous, source, &proof)
            && matches!(has_native_owner(previous), Ok(false)))
}

fn is_old_durable_codex(source: &Session, live: &HostSessionProof) -> bool {
    source.launch.provider == Provider::Codex
        && source.owns_codex_listener()
        && source.terminal.is_none()
        && matches!(
            source.native_continuity,
            chat::NativeContinuity::Durable { .. }
        )
        && source.has_valid_native_continuity()
        && source
            .proof
            .as_ref()
            .is_some_and(|old| old.is_complete() && old != live)
}

/// How the retained server of a saved Codex chat stopped.
pub(super) enum Stopped {
    /// Its holder parked it, and recorded the settings it ran with.
    Parked(Box<CodexParkedProof>),
    /// It ended in another way, such as by itself or by being killed. That
    /// leaves no record, so the processes there are have to show it.
    Ended,
}

impl Stopped {
    fn parked(&self) -> Option<&CodexParkedProof> {
        match self {
            Self::Parked(proof) => Some(proof),
            Self::Ended => None,
        }
    }
}

/// How the server of `source` stopped, or `None` while anything could still
/// write its conversation: a holder that runs but can't be reached, any
/// process with the thread open, or processes that can't be read.
fn stopped(
    host: &SharedHost,
    source: &Session,
    live: &HostSessionProof,
) -> Result<Option<Stopped>, ProtocolError> {
    if !is_old_durable_codex(source, live) {
        return Ok(None);
    }
    if let Some(parked) = parked_proof(source, live)? {
        return Ok(Some(Stopped::Parked(Box::new(parked))));
    }
    // Only a look: the start proves it again once nothing else can start.
    match require_ended_codex_execution(host, source, &live.boot_id) {
        Ok(()) => Ok(Some(Stopped::Ended)),
        Err(reason) => {
            tracing::info!(chat = %source.id, kind = ?reason.kind(), "a saved Codex chat's server isn't proved ended");
            Ok(None)
        }
    }
}

fn parked_proof(
    source: &Session,
    live: &HostSessionProof,
) -> Result<Option<CodexParkedProof>, ProtocolError> {
    crate::chat::native_holder::parked_codex_source(source, live).map_err(retryable_unavailable)
}

/// Open a chat whose server stopped only through explicit pane preparation or
/// a managed prompt. ResolveExisting may offer the action without taking it.
pub(in crate::host) fn reopen_stopped(
    host: &SharedHost,
    source: &Session,
    pane: Option<&PaneResumeOrigin>,
    under_agent_start_gate: bool,
) -> Result<Option<Session>, ProtocolError> {
    let live = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .proof()
        .clone();
    if !is_old_durable_codex(source, &live) {
        return Ok(None);
    }
    // A prior explicit prepare can have succeeded before its reply was lost.
    // A live successor blocks receipt discovery, so resolve its issued alias first.
    if let Ok(current) = super::resolve_upgrade(host, source) {
        return Ok(Some(current));
    }
    let Some(stopped) = stopped(host, source, &live)? else {
        return Ok(None);
    };
    if let Some((registry, agent)) = binding(host, source.id)? {
        let gate = (!under_agent_start_gate).then(|| agent_execution::start_gate(host, agent.id));
        let _start = gate
            .as_ref()
            .map(|gate| gate.lock().unwrap_or_else(|p| p.into_inner()));
        restore_managed(
            host,
            source,
            registry,
            agent.id,
            Some((stopped, pane.cloned())),
            false,
            OPENING_SAVED,
        )?;
        return super::resolve_upgrade(host, source).map(Some);
    }
    let Some(pane) = pane else {
        return match stopped {
            Stopped::Parked(_) => Err(retryable_unavailable(
                "Reopen the paused Codex conversation from its saved pane.",
            )),
            // Such as a chat that was closed since. The ordinary start reopens
            // it, and asks for its own proof that the chat ended.
            Stopped::Ended => Ok(None),
        };
    };
    if &pane.source != source {
        return Err(retryable_unavailable(
            "The pane changed before Codex could reopen.",
        ));
    }
    if has_native_owner(source)? {
        return Err(retryable_unavailable(
            "A Codex holder still owns this conversation.",
        ));
    }
    let registry = crate::host::workspace::writer(host)?;
    registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .require_open_pane_resume_origin(pane)
        .map_err(retryable_unavailable)?;
    let reconnect = Reconnect {
        registry,
        previous: source.clone(),
        stopped: Some(stopped),
        pane: Some(pane.clone()),
        managed: false,
        patience: OPENING_SAVED,
    };
    let (_, published) = start_publishing(
        host,
        0,
        reconnect.launch_source(),
        None,
        false,
        None,
        Default::default(),
        None,
        None,
        None,
        Some(&reconnect),
        None,
        None,
    )?
    .into_response(host)?;
    drop(published);
    super::resolve_upgrade(host, source).map(Some)
}

/// Resolve may reopen the exact registered conversation after a daemon loss.
/// An unowned saved pane still has an attachment-only Resolve operation.
/// `patience` is how long its provider may take to open the conversation, by
/// who waits for it.
pub(in crate::host) fn restore(
    host: &SharedHost,
    source: &Session,
    patience: Duration,
) -> Result<bool, ProtocolError> {
    if source.launch.provider != Provider::Codex {
        return Ok(false);
    }
    let Some((registry, agent)) = binding(host, source.id)? else {
        return Ok(false);
    };
    let starts = agent_execution::start_gate(host, agent.id);
    let _starting = starts.lock().unwrap_or_else(|p| p.into_inner());
    restore_managed(host, source, registry, agent.id, None, false, patience)
}

/// Resume a finished run's conversation for a start from its saved transcript,
/// under the agent that still holds it. The daemon that ran it is gone, so the
/// agent moves to the new provider only once that has opened the thread.
/// `None` leaves the start to the ordinary path.
pub(super) fn resume_finished_run(
    host: &SharedHost,
    client: ClientId,
    reader: &Session,
) -> Result<Option<Session>, ProtocolError> {
    if !reader.owns_codex_listener() {
        return Ok(None);
    }
    let Some((registry, agent)) = binding(host, reader.id)? else {
        return Ok(None);
    };
    // A managed prompt or resume already holds this gate.
    let gate = (client != agent_execution::EXECUTION_CLIENT)
        .then(|| agent_execution::start_gate(host, agent.id));
    let _start = gate
        .as_ref()
        .map(|gate| gate.lock().unwrap_or_else(|p| p.into_inner()));
    let finished = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .finished_run_source(reader)
        .map_err(retryable_unavailable)?;
    let Some(mut finished) = finished.filter(|finished| finished.proof != reader.proof) else {
        return Ok(None);
    };
    finished.native_continuity = chat::NativeContinuity::ReconnectOnly;
    validate_proof(reader.proof.as_ref(), host.proof())?;
    restore_managed(
        host,
        &finished,
        registry,
        agent.id,
        None,
        true,
        OPENING_SAVED,
    )?;
    super::resolve_upgrade(host, &finished).map(Some)
}

/// [`restore`] for a prompt or a resume that waits for the conversation and
/// already holds the agent's start gate.
pub(in crate::host) fn restore_under_start_gate(
    host: &SharedHost,
    source: &Session,
    registry: SharedRegistry,
    agent: AgentId,
) -> Result<bool, ProtocolError> {
    restore_managed(host, source, registry, agent, None, false, OPENING_SAVED)
}

/// `over_transcript` has the provider replace the saved transcript this daemon
/// may show of a finished run. Anything else leaves that standing.
fn restore_managed(
    host: &SharedHost,
    source: &Session,
    registry: SharedRegistry,
    agent: AgentId,
    stopped: Option<(Stopped, Option<PaneResumeOrigin>)>,
    over_transcript: bool,
    patience: Duration,
) -> Result<bool, ProtocolError> {
    let gate = agent_execution::agent_gate(host, agent);
    let _dispatch = gate.lock().unwrap_or_else(|p| p.into_inner());
    let agent = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .agent(agent)
        .map_err(retryable_unavailable)?;
    // A concurrent window may already have recovered the agent while we
    // waited. Its exact alias is checked by resolve_upgrade.
    let proof = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state
            .chats
            .get(&source.id)
            .is_some_and(|record| !(over_transcript && record.handle().is_read_only_history()))
        {
            return Ok(true);
        }
        state.proof().clone()
    };
    let Some(HostedSession::Chat(previous)) = &agent.session else {
        return Err(unavailable("The agent no longer has this conversation"));
    };
    let mut previous = previous.clone();
    if over_transcript {
        // The run ended and its provider with it, so none is left to rejoin,
        // and another version of Codex may take the thread up.
        previous.native_continuity = chat::NativeContinuity::ReconnectOnly;
    }
    let previous = &previous;
    let allowed = if stopped.is_some() {
        !agent.closed && agent.console.is_none() && previous == source
    } else {
        matches_saved_chat(&agent, previous, source, &proof)
    };
    if !allowed {
        return Err(retryable_unavailable(
            "The agent's exact saved Codex conversation is unavailable for reconnect",
        ));
    }
    reconcile_startup(host, &registry, agent.id).map_err(retryable_unavailable)?;
    if has_native_owner(previous)? {
        return Err(retryable_unavailable(
            "The agent's earlier Codex holder still owns this conversation",
        ));
    }
    let opened = agent_execution::working_directory::for_conversation(&registry, previous)
        .map_err(retryable_unavailable)?
        .ok_or_else(|| unavailable("The agent's working directory could not be pinned"))?;
    let context = Arc::new(ExecutionContext::new(Some(opened.directory.clone())));
    let mut successor = previous.clone();
    successor.proof = Some(proof);
    let successor = HostedSession::Chat(successor);
    let (stopped, pane) = stopped.map_or((None, None), |(stopped, pane)| (Some(stopped), pane));
    let reconnect = Reconnect {
        registry,
        previous: previous.clone(),
        stopped,
        pane,
        managed: true,
        patience,
    };
    host.execution_startups()
        .insert(agent.id, (successor, context.clone()));
    let response = start_publishing(
        host,
        agent_execution::EXECUTION_CLIENT,
        reconnect.launch_source(),
        None,
        false,
        None,
        Default::default(),
        Some(context),
        None,
        None,
        Some(&reconnect),
        None,
        None,
    )
    .and_then(|started| started.into_response(host));
    match response {
        Ok(_) => {
            host.execution_startups().remove(&agent.id);
            if let Err(error) = opened.started(&reconnect.registry) {
                tracing::warn!(agent = %agent.id, %error, "The agent's directory was not recorded");
            }
            Ok(true)
        }
        Err(mut failure) => {
            if let Err(cleanup) = reconcile_startup(host, &reconnect.registry, agent.id) {
                failure.message.push_str(&format!(
                    ". Reconnect cleanup is incomplete ({cleanup}); retry to finish cleanup"
                ));
            }
            Err(failure)
        }
    }
}

pub(super) struct Reconnect {
    pub(super) registry: SharedRegistry,
    previous: Session,
    pub(super) stopped: Option<Stopped>,
    pub(super) pane: Option<PaneResumeOrigin>,
    managed: bool,
    /// How long the provider may take to open the saved conversation.
    pub(super) patience: Duration,
}

#[cfg(test)]
thread_local! {
    /// Lets a test meet a reconnect on its own thread as the wait for its
    /// provider begins. Given the reconnect's patience, it returns what is
    /// left of it, so that a test need not sleep through the rest.
    pub(in crate::host) static CONFIRMING: std::cell::RefCell<Option<Box<dyn FnOnce(Duration) -> Duration>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(super) fn confirming(patience: Duration) -> Duration {
    match CONFIRMING.take() {
        Some(hook) => hook(patience),
        None => patience,
    }
}

impl Reconnect {
    pub(super) fn previous_id(&self) -> TerminalId {
        self.previous.id
    }

    /// The settings its parked server ran with, which the next one keeps.
    pub(super) fn parked(&self) -> Option<&CodexParkedProof> {
        self.stopped.as_ref().and_then(Stopped::parked)
    }

    /// Whether its next server looks up the shell's PATH again, as any other
    /// start does: Codex can have moved since it stopped. The settings a parked
    /// one recorded leave that lookup out.
    #[cfg(target_os = "linux")]
    pub(super) fn refreshes_path(&self) -> bool {
        self.stopped.is_some()
    }

    pub(super) fn parked_previous(&self) -> Option<&Session> {
        self.parked().map(|_| &self.previous)
    }

    fn launch_source(&self) -> Session {
        let mut requested = self.previous.clone();
        if self.stopped.is_some() {
            requested.native_continuity = chat::NativeContinuity::ReconnectOnly;
        }
        requested
    }

    pub(super) fn thread(&self) -> &str {
        self.previous
            .launch
            .session_id
            .as_deref()
            .expect("named conversation")
    }

    pub(super) fn stop_previous(&self) -> Result<(), ProtocolError> {
        if !self.managed {
            return Ok(());
        }
        self.registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .stop_agent_process(
                &HostedSession::Chat(self.previous.clone()),
                chat::now_ms().unwrap_or(0),
            )
            .map_err(retryable_unavailable)?;
        Ok(())
    }

    pub(super) fn bind(
        &self,
        registry: &mut Registry,
        state: &mut HostState,
        session: &Session,
        instance: uuid::Uuid,
    ) -> Result<(), String> {
        if !chat::is_upgrade_recovery(&self.previous, session) {
            return Err("The restarted Codex conversation could not take over the agent".into());
        }
        if let Some(pane) = &self.pane {
            registry.require_open_pane_resume_origin(pane)?;
        }
        if self.managed {
            if !registry.adopt_successor(&self.previous, session, None)? {
                return Err(
                    "The restarted Codex conversation could not take over the agent".into(),
                );
            }
        } else {
            let lineage = registry
                .session_lineage(self.previous.id)?
                .unwrap_or(crate::agent_execution::Lineage(self.previous.id));
            if registry.lineage_agent(lineage)?.is_some() {
                return Err(
                    "The pane's Codex conversation acquired a managed owner before reopening"
                        .into(),
                );
            }
            if !registry.adopt_resumed_chat_pane(&self.previous, session)? {
                return Err(
                    "The reopened Codex conversation no longer belongs to the saved pane".into(),
                );
            }
        }
        // A pane may have been attached just before the original thread ID
        // was recorded. Both descriptors identify the same prior provider.
        let mut issued = self.previous.clone();
        if self.stopped.is_none() {
            issued.launch.session_id = None;
        }
        state
            .upgrade_chats
            .entry(session.id)
            .or_default()
            .push(ChatSource {
                source: issued,
                launch: self.previous.launch.clone(),
            });
        let work = state.chat_work(session.id, instance);
        state.idle_adoptions.insert(session.id, work);
        Ok(())
    }
}

/// Reconcile an unpublished replacement while holding the agent's dispatch
/// gate. The old stopped marker says nothing about this newer provider.
pub(in crate::host) fn reconcile_startup(
    host: &SharedHost,
    registry: &SharedRegistry,
    agent: AgentId,
) -> Result<(), String> {
    let Some((source, context)) = host.execution_startups().get(&agent) else {
        return Ok(());
    };
    if context.reconcile_cleanup()? == LaunchOutcome::Uncertain {
        return Err("The reconnect provider's teardown is still unconfirmed".into());
    }
    registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .retire_agent_authority(&source)?;
    host.execution_startups().remove(&agent);
    Ok(())
}
