//! Serialize automatic cleanup with interactive ownership changes.
//! Answering a request that can grant the agent something is not: an owner
//! whose approvals are limited relies on a person to give that answer.
use super::*;
use crate::agent_execution::permission::Ceiling;
use crate::chat::failure::delivery;
use crate::host::{chat::Availability, model::Widening, state::DeliberateClose};
use crate::terminal_ipc::{ProtocolError, ProtocolErrorCode};
use crate::upgrade::handoff::CloseReason;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::host) enum Reconciliation {
    Closed,
    Idle,
    /// The exact owned provider is busy or changed before idle close; retain its slot.
    Busy,
    /// The run is over, and subagents of it are still at work or being stopped,
    /// or its agent may yet pass on what they found.
    /// Look again in a minute; nothing else need tell that they have ended.
    LeftAtWork,
    /// The provider finished and its console still has time to print the result.
    AwaitingConsoleOutput,
    UserOwned,
}

/// Who operates an agent from its conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::host) enum Operator {
    /// The person, who takes the agent over from its owner by it.
    Person,
    /// An agent with Full approvals, which takes nothing over: the agent
    /// keeps its owner, its controls and its run, and nothing records the
    /// person as having done it.
    Agent,
}

/// Who `client` operates an agent as, from its approvals as they are now, or
/// why it may operate none: a process cagents runs that hasn't said which
/// session it is, a connection that relays a linked computer's mail, and
/// cagents' own work are neither. The caller holds neither the host's nor the
/// registry's lock.
pub(in crate::host) fn operator(
    host: &SharedHost,
    client: ClientId,
) -> Result<Operator, ProtocolError> {
    if client == EXECUTION_CLIENT {
        return Err(ProtocolError::new(
            ProtocolErrorCode::PermissionDenied,
            "cagents' own work operates no agent as somebody",
            false,
        ));
    }
    match super::terminals::connection_lineage(host, client)? {
        None => Ok(Operator::Person),
        Some(_) => super::terminals::require_full(host, client).map(|()| Operator::Agent),
    }
}

/// Why an agent that another agent gave more than its owner may have takes
/// nothing from that owner. The owner also reads it where its own approvals
/// can't be told, so it doesn't say which of the two are wider.
pub(super) const WIDENED: &str = "An agent with Full approvals gave this agent approvals that yours aren't known to cover, so it takes no more prompts or answers from you. Start another with `cagents agent spawn`, or ask the person to choose this one's permission mode in its pane, which lets you go on with it";

/// Gives the agent `id` back to its owner, the agent session `authority` is,
/// where another agent widened it and the owner may have what it was given.
/// Refuses the owner while it may not, and ends what it had waiting. The
/// caller holds neither the host's nor the registry's lock, nor the agent's
/// gates.
pub(super) fn take_back(
    host: &SharedHost,
    authority: &Authority,
    id: AgentId,
) -> Result<(), String> {
    let registry = registry(host)?;
    let (widening, provider) = {
        let store = registry.lock().unwrap_or_else(|p| p.into_inner());
        let Some(widening) = store.agent_widening(id)? else {
            return Ok(());
        };
        (widening, store.agent(id)?.spec.provider)
    };
    if caller_ceiling(host, authority)?.is_some_and(|ceiling| !widening.within(provider, &ceiling))
    {
        end_waiting(host, &registry, id)?;
        return Err(WIDENED.into());
    }
    registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .forget_agent_widening(id, &widening)?;
    // What waited to learn what the owner may do goes now.
    super::mailbox::wake(host);
    Ok(())
}

/// Ends the prompts the owner of the agent `id` has waiting, unsent.
fn end_waiting(host: &SharedHost, registry: &SharedRegistry, id: AgentId) -> Result<(), String> {
    let gate = start_gate(host, id);
    let _starting = gate.lock().unwrap_or_else(|p| p.into_inner());
    let waiting = {
        let store = registry.lock().unwrap_or_else(|p| p.into_inner());
        let mut waiting = Vec::new();
        for run in store.unfinished_agent_runs(id)? {
            if store.agent_run_is_queued(run.id)? && is_owners_prompt(&store, run.id)? {
                waiting.push(run.id);
            }
        }
        waiting
    };
    let mut ended = false;
    for run in waiting {
        ended |= finish_failure_registry(registry, run, State::Failed, WIDENED.into());
    }
    if ended {
        announce(host, registry);
    }
    Ok(())
}

/// Whether `run` is a prompt of its agent's owner that the agent has yet to
/// begin, rather than one it goes on with.
fn is_owners_prompt(store: &Registry, run: RunId) -> Result<bool, String> {
    Ok(store.agent_run_is_owners(run)? && !store.agent_run_resumes_after_update(run)?)
}

/// What becomes of a waiting prompt once its agent could take it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Waiting {
    Goes,
    /// Its owner's approvals can't be told now. The owner's next request says
    /// what they are, and [`take_back`] settles it.
    Waits,
    /// Its owner may not have what another agent gave the agent.
    Ends,
}

/// What becomes of `run`, which waits for `agent`. The caller holds neither
/// the host's nor the registry's lock.
pub(super) fn waiting(
    host: &SharedHost,
    registry: &SharedRegistry,
    agent: &Agent,
    run: RunId,
) -> Result<Waiting, String> {
    let Origin::Child { parent } = &agent.origin else {
        return Ok(Waiting::Goes);
    };
    let widening = {
        let store = registry.lock().unwrap_or_else(|p| p.into_inner());
        match store.agent_widening(agent.id)? {
            Some(widening) if is_owners_prompt(&store, run)? => widening,
            _ => return Ok(Waiting::Goes),
        }
    };
    Ok(match owner_ceiling(host, *parent) {
        None => Waiting::Waits,
        Some(ceiling) if widening.within(agent.spec.provider, &ceiling) => Waiting::Goes,
        Some(_) => Waiting::Ends,
    })
}

/// What the agent session `owner` may do, or `None` where that can't be told.
/// One whose idle provider was stopped has what its conversation last
/// confirmed, which it goes on in; a linked computer's has what its
/// connections here vouch for. Unlike [`lineage_ceiling`], which counts a
/// session that no longer runs as asking. The caller holds neither the host's
/// nor the registry's lock.
fn owner_ceiling(host: &SharedHost, owner: Lineage) -> Option<Ceiling> {
    if let Some(ceiling) = host.peers().lock().lineage_ceiling(owner) {
        return Some(ceiling).filter(Ceiling::is_known);
    }
    let depth = crate::agent_execution::MAX_PARENT_DEPTH;
    let stopped = {
        let registry = registry(host).ok()?;
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        let mut sessions = registry.lineage_succession(owner).ok()?;
        if !sessions.contains(&owner.0) {
            sessions.push(owner.0);
        }
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if sessions.iter().any(|session| state.is_live(session)) {
            None
        } else {
            let latest = sessions
                .iter()
                .find_map(|session| state.chats.get(session))?;
            Some(latest.session())
        }
    };
    let ceiling = match stopped {
        None => lineage_ceiling(host, owner, depth),
        Some(source) => {
            let (handle, _) = host
                .chat_presentation()
                .chat_ceiling_context_for_source(&source)?;
            // It goes on in another mode than the one it last had.
            let owed = handle
                .confirmed_session_id()
                .and_then(|conversation| host.services().owed_modes().get(&conversation));
            if owed.is_some() && owed != handle.permission_mode() {
                return None;
            }
            session_ceiling(host, HostedSession::Chat(source), None, depth)
        }
    };
    ceiling.ok().filter(Ceiling::is_known)
}

/// What someone who isn't an agent's owner lets it do from now on.
pub(super) enum Given {
    /// This permission mode, as its chat or its launch names it.
    Mode(String),
    /// More without asking, whatever its mode.
    Rules,
}

impl Given {
    fn by(command: &Command) -> Option<Self> {
        match command {
            Command::SetPermissionMode { mode } => Some(Self::Mode(mode.clone())),
            Command::UpdatePermissionSettings { update } => {
                update.may_allow_more().then_some(Self::Rules)
            }
            _ => None,
        }
    }

    /// What `action` gives the agent of `provider` that asks `request` past
    /// that request. A refusal gives nothing, however long it lasts.
    pub(super) fn by_answer(
        provider: crate::agent::Provider,
        request: &chat::Request,
        action: &str,
    ) -> Option<Self> {
        if request.kind == chat::RequestKind::Plan {
            return chat::plan_approval_mode(action).map(|mode| Self::Mode(mode.to_owned()));
        }
        let refuses = ["deny", "decline", "reject", "cancel"]
            .iter()
            .any(|word| action.starts_with(word));
        let lasts = request.actions.iter().any(|choice| {
            choice.id == action && !crate::automations::prompts::may_choose(request, choice)
        });
        (answer_grants(provider, request.kind) && lasts && !refuses).then_some(Self::Rules)
    }
}

/// What `agent` has that its owner isn't known to be allowed once `operator`
/// gave it `given`, where `before` was. What the person chooses is theirs to
/// choose, as is what an owner that may have it keeps.
fn widening(
    host: &SharedHost,
    agent: &Agent,
    before: Option<&Widening>,
    operator: Operator,
    given: &Given,
) -> Option<Widening> {
    let Origin::Child { parent } = &agent.origin else {
        return None;
    };
    let provider = agent.spec.provider;
    let covered = |widening: &Widening| {
        owner_ceiling(host, *parent).is_some_and(|ceiling| widening.within(provider, &ceiling))
    };
    match (operator, given) {
        (Operator::Person, Given::Mode(_)) => None,
        (Operator::Agent, Given::Mode(mode)) if before != Some(&Widening::Rules) => {
            let given = Widening::Mode(mode.clone());
            if covered(&given) {
                return None;
            }
            let current = agent
                .session
                .as_ref()
                .and_then(|session| host.chat_presentation().stream(session.id()))
                .map(|stream| stream.lock().handle.clone())
                .and_then(|handle| handle.permission_mode());
            // One that allows no more than what it had is no widening, though
            // its owner may have less by now.
            let narrower = current.is_some_and(|current| {
                crate::agent_execution::permission::allows_no_more(provider, &current, mode)
            });
            (before.is_some() || !narrower).then_some(given)
        }
        (Operator::Agent, Given::Rules) if !covered(&Widening::Rules) => Some(Widening::Rules),
        _ => before.cloned(),
    }
}

/// Runs `apply`, by which `operator` gives `agent` what `given` says. What of
/// it the agent's owner isn't known to be allowed is kept before that, under
/// the agent's gate, which the caller holds, so no prompt or answer of the
/// owner reaches the agent in between. A refused change leaves what was kept as
/// it was; one that may have been made, by the `reason` it gave no answer for,
/// keeps the wider of the two. The caller holds neither the host's nor the
/// registry's lock.
pub(super) fn giving<R, E>(
    host: &SharedHost,
    agent: &Agent,
    operator: Operator,
    given: &Given,
    failed: impl Fn(String) -> E,
    reason: impl Fn(&E) -> &str,
    apply: impl FnOnce() -> Result<R, E>,
) -> Result<R, E> {
    let registry = registry(host).map_err(&failed)?;
    let before = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .agent_widening(agent.id)
        .map_err(&failed)?;
    let after = widening(host, agent, before.as_ref(), operator, given);
    if after == before {
        return apply();
    }
    let keep = |widening: Option<&Widening>| {
        registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .set_agent_widening(agent.id, widening)
    };
    keep(after.as_ref()).map_err(&failed)?;
    let applied = apply();
    match &applied {
        // A prompt that waited because of what was kept can go now.
        Ok(_) => super::mailbox::wake(host),
        Err(error) => {
            let kept = if crate::chat::failure::unacknowledged(reason(error)) {
                Widening::either(agent.spec.provider, before, after.clone())
            } else {
                before
            };
            if kept != after
                && let Err(error) = keep(kept.as_ref())
            {
                tracing::warn!(agent = %agent.id, %error, "cannot take back what a refused change made of an agent");
            }
        }
    }
    applied
}

#[cfg(test)]
pub(in crate::host) fn interactive<R: From<ServerResponse>>(
    host: &SharedHost,
    client: ClientId,
    request: ClientRequest,
    apply: impl FnOnce(ClientRequest) -> Result<R, ProtocolError>,
) -> Result<R, ProtocolError> {
    interactive_unless(host, client, request, |_| Ok(false), apply)
}

/// Runs `apply`, a `request` of the person or of an agent that may operate the
/// agent it is for, unless `came_late` says, when nothing else can give the
/// agent work, that the request was for what is over by now. It is then done,
/// and leaves the agent, its owner and what waits as they are. `came_late` is
/// told whether a run waits for its provider to take a prompt.
///
/// A person who directs the agent with it takes the agent over first. An agent
/// doesn't: see [`Operator`].
pub(in crate::host) fn interactive_unless<R: From<ServerResponse>>(
    host: &SharedHost,
    client: ClientId,
    request: ClientRequest,
    came_late: impl FnOnce(bool) -> Result<bool, ProtocolError>,
    apply: impl FnOnce(ClientRequest) -> Result<R, ProtocolError>,
) -> Result<R, ProtocolError> {
    if client == EXECUTION_CLIENT {
        return apply(request);
    }
    let (id, claims) = match &request {
        ClientRequest::ChatCommand { chat_id, command }
        | ClientRequest::ChatDeliver {
            chat_id, command, ..
        } => (*chat_id, chat_command_takes_control(host, command)),
        ClientRequest::ChatReturnTerminal { chat_id } => (*chat_id, true),
        ClientRequest::ChatCommitTerminal { terminal_id } => (*terminal_id, false),
        ClientRequest::ChatClose { chat_id } => (*chat_id, false),
        _ => return apply(request),
    };
    let Some(registry) = host.services().execution_registry() else {
        return apply(request);
    };
    let unavailable =
        |message: String| ProtocolError::new(ProtocolErrorCode::TerminalUnavailable, message, true);
    let agent = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .agent_for_session(id)
        .map_err(unavailable)?;
    let Some(agent) = agent else {
        return apply(request);
    };
    // Answering a request that can grant the agent something, such as a tool
    // approval its limited owner was refused, or a daemon-originated sandbox
    // escape prompt, answers for that owner, who keeps the agent's controls.
    let claims = claims
        && match &request {
            ClientRequest::ChatCommand { command, .. }
            | ClientRequest::ChatDeliver { command, .. } => {
                if answers_sandbox_request(command) {
                    false
                } else {
                    let handle = host
                        .chat_presentation()
                        .stream(id)
                        .map(|stream| stream.lock().handle.clone());
                    !handle
                        .is_some_and(|handle| answers_grant(&handle, agent.spec.provider, command))
                }
            }
            _ => true,
        };
    // Whoever directs the agent needs its conversation to be the one they are
    // attached to, with nothing on its way that changes it; only the person
    // takes the agent over by it.
    let agent_directs = claims && operator(host, client)? == Operator::Agent;
    // A background run is shown because it asked something, so answering it is
    // what the person was asked for. The conversation stays the automation's,
    // whose next run goes on with it, until they send a message of their own.
    let claims = claims
        && !(answers_request(&request)
            && registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .automation_shown_while_waiting(&agent)
                .map_err(unavailable)?);
    // A conversation this daemon restarted may not have taken its agent over
    // when it started, as when the earlier process was not yet known to have
    // ended. Adoption proves that again under the agent's gate, so a window
    // attached to the restart tries once before being refused.
    if claims && let Some(successor) = running_successor(host, client, &agent, id) {
        successor.follow(host);
    }
    let gate = agent_gate(host, agent.id);
    let mut dispatch = gate.lock().unwrap_or_else(|p| p.into_inner());
    // The gate can be held while the agent's next turn is given.
    let next_waiting = dispatch
        .as_ref()
        .is_some_and(|claim| claim.admission.is_some());
    if came_late(next_waiting)? {
        return Ok(ServerResponse::Accepted.into());
    }
    // A setting that is refused doesn't take the agent over, which would end
    // the run its conversation moves with.
    if claims
        && let ClientRequest::ChatCommand { command, .. }
        | ClientRequest::ChatDeliver { command, .. } = &request
        && super::continuation::settings_on_the_way(host, id, command)
    {
        return Err(unavailable(super::continuation::SETTINGS_ON_THE_WAY.into()));
    }
    if claims {
        // Read under the gate: an adoption may have moved the agent since.
        let agent = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .agent(agent.id)
            .map_err(unavailable)?;
        let refusal = match host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .chats
            .get(&id)
        {
            None => Some(delivery::DETACHED_REQUEST),
            Some(record) if !record.has_subscriber(client) => Some(delivery::DETACHED_REQUEST),
            Some(record)
                if !agent.session.as_ref().is_some_and(|source| {
                    source.same_process(&HostedSession::Chat(record.session()))
                }) =>
            {
                Some(delivery::UNFOLLOWED_RESTART)
            }
            Some(_) => None,
        };
        if let Some(refusal) = refusal {
            return Err(unavailable(refusal.into()));
        }
        let interrupts = matches!(
            &request,
            ClientRequest::ChatCommand {
                command: Command::Interrupt,
                ..
            }
        );
        let withdraws = interrupts && dispatch.is_some();
        if agent_directs {
            // With no takeover to end it, a run that waits to go on after it
            // was cut off would go on in spite of the interrupt, so it is
            // given up as its owner's interrupt gives it up.
            if interrupts {
                forgo_continuations(host, &registry, agent.id).map_err(unavailable)?;
            }
        } else {
            if withdraws {
                // The person stops the run itself, so not even an answer its
                // provider saved is how it ends.
                keep_cut_turn_of(host, &registry, agent.id);
            }
            if claim_from_owner(host, &registry, &agent).map_err(unavailable)? {
                announce(host, &registry);
            }
        }
        // Stopping a run whose provider is still starting withdraws its prompt;
        // otherwise its dispatcher would deliver it once the provider is ready.
        // The provider has no turn yet, so the interrupt stops there. Who
        // stopped it is noted first: a message the withdrawn run was made of
        // goes back to the courier.
        if withdraws {
            let who = if agent_directs {
                Who::Owner
            } else {
                Who::Person
            };
            super::continuation::interrupted_by(host, id, who);
            withdraw_undelivered(host, &mut dispatch, None).map_err(unavailable)?;
            return Ok(ServerResponse::Accepted.into());
        }
        if let ClientRequest::ChatCommand { command, .. }
        | ClientRequest::ChatDeliver { command, .. } = &request
            && let Some(given) = Given::by(command)
        {
            let operator = if agent_directs {
                Operator::Agent
            } else {
                Operator::Person
            };
            return giving(
                host,
                &agent,
                operator,
                &given,
                unavailable,
                |error: &ProtocolError| error.message.as_str(),
                || apply(request),
            );
        }
    }
    apply(request)
}

/// Takes the agent whose conversation `chat` is, if it is one's, over from its
/// owner, as a message the person sends it does. An agent that may operate it
/// leaves it with its owner: see [`Operator`].
pub(in crate::host) fn take_over(
    host: &SharedHost,
    client: ClientId,
    chat: TerminalId,
) -> Result<(), ProtocolError> {
    let Some(registry) = host.services().execution_registry() else {
        return Ok(());
    };
    let unavailable =
        |message: String| ProtocolError::new(ProtocolErrorCode::TerminalUnavailable, message, true);
    let agent = || {
        registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .agent_for_session(chat)
            .map_err(unavailable)
    };
    let Some(bound) = agent()?.filter(|agent| !agent.closed) else {
        return Ok(());
    };
    if operator(host, client)? == Operator::Agent {
        return Ok(());
    }
    let gate = agent_gate(host, bound.id);
    let _dispatch = gate.lock().unwrap_or_else(|p| p.into_inner());
    // Read under the gate: an adoption may have moved the agent since.
    let Some(agent) = agent()?.filter(|agent| agent.id == bound.id) else {
        return Err(unavailable(delivery::UNFOLLOWED_RESTART.into()));
    };
    if claim_from_owner(host, &registry, &agent).map_err(unavailable)? {
        announce(host, &registry);
    }
    Ok(())
}

/// Gives the conversation of `agent` to the person who operates it, and says
/// whether that took it from its automation. Requires the agent's gate, and
/// neither the host's nor the registry's lock.
///
/// A run that waits to go on after it was cut off won't any more. What its
/// turn did is read now, before what the person does: Claude's transcript
/// doesn't say where the run's turn ends and theirs begins. Codex's does, so a
/// turn its process is still at is left to be read once it is over. Where it
/// can't be read, the person takes over all the same.
pub(in crate::host) fn claim_from_owner(
    host: &SharedHost,
    registry: &SharedRegistry,
    agent: &Agent,
) -> Result<bool, String> {
    let cut = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .uncounted_cut_run(agent.id);
    match cut {
        Ok(Some(run)) => {
            if let Some(chat) = hosted_chat(agent) {
                let turn = match chat.launch.provider {
                    crate::agent::Provider::Codex => CutTurn::MayGoOn,
                    _ => CutTurn::Over,
                };
                settle_cut_turn(host, registry, run, chat, turn);
            }
        }
        Ok(None) => {}
        Err(error) => {
            tracing::warn!(agent = %agent.id, %error, "cannot find a run that was cut off");
        }
    }
    registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .claim_chat_interaction(agent)
}

fn chat_command_takes_control(host: &SharedHost, command: &Command) -> bool {
    command.directs_agent() && !stops_for_update(host, command)
}

fn answers_request(request: &ClientRequest) -> bool {
    matches!(
        request,
        ClientRequest::ChatCommand { command, .. } | ClientRequest::ChatDeliver { command, .. }
            if command.answered_request().is_some()
    )
}

fn answers_sandbox_request(command: &Command) -> bool {
    matches!(
        command,
        Command::Answer { request_id, .. } if crate::chat::is_sandbox_request_id(request_id)
    )
}

#[cfg(target_os = "linux")]
pub(in crate::host) fn claims_deferred_interaction(
    host: &SharedHost,
    handle: &chat::runtime::Handle,
    provider: crate::agent::Provider,
    command: &Command,
) -> bool {
    chat_command_takes_control(host, command)
        && !answers_sandbox_request(command)
        && !answers_grant(handle, provider, command)
}

#[cfg(target_os = "linux")]
pub(super) fn deferred_interactive_record(
    state: &HostState,
    id: TerminalId,
) -> Option<&crate::host::chat::Record> {
    state.chats.get(&id).filter(|record| {
        record.session().proof.as_ref() == Some(state.proof())
            && state.workspace_deferred_interaction.get(&id) == Some(&record.execution_instance())
    })
}

/// Whether `command` stops a background subagent while a confirmed update
/// holds new turns. The update stops a turn's background subagents this way
/// before it suspends the turn, and the person who confirmed it expects the
/// agent's run to carry on after the update. Taking the agent over would end
/// that run instead, and change the scope they confirmed under the update.
/// Stopping a subagent issues no work, so it takes the agent over from no
/// one while an update is stopping everything anyway.
fn stops_for_update(host: &SharedHost, command: &Command) -> bool {
    matches!(command, Command::StopSubagent { .. }) && mailbox::defers_for_update(host)
}

/// The process this daemon runs as conversation `id` for `client`, attached
/// to it, when `agent` is bound to an earlier one under the same ID.
fn running_successor(
    host: &SharedHost,
    client: ClientId,
    agent: &Agent,
    id: TerminalId,
) -> Option<RestartAttachment<'static>> {
    let state = host.lock().unwrap_or_else(|p| p.into_inner());
    let record = state.chats.get(&id)?;
    let running = HostedSession::Chat(record.session());
    if agent
        .session
        .as_ref()
        .is_some_and(|bound| bound.id() == id && !bound.same_process(&running))
    {
        RestartAttachment::capture(&state, &record.session(), Some(client), None)
    } else {
        None
    }
}

/// Reconcile only the exact finished firing inspected by the scheduler. A
/// later run or interactive ownership change invalidates that receipt. A close
/// is reported only after normal synchronous teardown (or its durable receipt).
#[cfg(test)]
pub(in crate::host) fn reconcile_agent_run(
    host: &SharedHost,
    expected: &Run,
    retire: bool,
) -> Result<Reconciliation, String> {
    let control = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .control_gate
        .clone();
    let _control = control.shared();
    let release = if retire {
        AutomationRelease::Close
    } else {
        AutomationRelease::Reuse
    };
    reconcile_agent_run_under_control(host, expected, release)
}

/// What the scheduler needs proved before releasing a finished firing.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::host) enum AutomationRelease {
    Close,
    Fresh,
    Reuse,
}

/// What becomes of the subagents a run's turn left at work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lingering {
    /// They end by themselves, and the run is let go of then.
    Wait,
    /// Nobody waits for what they make any more.
    Stop,
    /// They ought to have ended. The person is told what still runs.
    GiveUp,
}

/// `held` is how long they have been there since the run ended, and `waiting`
/// for how long each has only waited on background work of its own, such as a
/// server it started, which may never end.
fn lingering(ended: State, held: Duration, waiting: Option<Duration>) -> Lingering {
    const MINUTE: Duration = Duration::from_secs(60);
    /// How long one asked to stop has for it.
    const STOPS: Duration = MINUTE.saturating_mul(5);
    const WAITS: Duration = MINUTE.saturating_mul(60);
    const WORKS: Duration = MINUTE.saturating_mul(6 * 60);
    match (ended, waiting) {
        (State::Succeeded, None) if held >= WORKS => Lingering::GiveUp,
        (State::Succeeded, None) => Lingering::Wait,
        (State::Succeeded, Some(waiting)) if waiting >= WAITS + STOPS => Lingering::GiveUp,
        (State::Succeeded, Some(waiting)) if waiting >= WAITS => Lingering::Stop,
        (State::Succeeded, Some(_)) => Lingering::Wait,
        // Stopped or failed: they would go on changing files for no one.
        _ if held >= STOPS => Lingering::GiveUp,
        _ => Lingering::Stop,
    }
}

/// A provider tells an agent what a subagent found in a turn of its own, which
/// starts a while after the subagent ends. Closing the chat before that turn
/// would lose the report.
const LAST_REPORT: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 60 });

const NOT_IDLE: &str = "The provider is not idle; automatic cleanup did not stop it";

/// Management RPC variant; its caller already holds the daemon control gate.
pub(in crate::host) fn reconcile_agent_run_under_control(
    host: &SharedHost,
    expected: &Run,
    release: AutomationRelease,
) -> Result<Reconciliation, String> {
    if !expected.state.is_terminal() || expected.state == State::Interrupted {
        return Err("An unfinished or uncertain run cannot be automatically reconciled".into());
    }
    super::super::client::ensure_control_open(host).map_err(|error| error.message)?;
    let gate = agent_gate(host, expected.agent);
    let dispatch = gate.lock().unwrap_or_else(|p| p.into_inner());
    let registry = registry(host)?;
    let (agent, keep_pane, keep_history, stopped) = {
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        let agent = registry.agent(expected.agent)?;
        if !matches!(agent.origin, Origin::Automation { .. }) {
            return Err("Automatic cleanup requires an automation-owned agent".into());
        }
        if !agent.closed
            && (registry.automation_chat_detached(agent.id)?
                || registry.agent_is_interactive(agent.id)?)
        {
            return Ok(Reconciliation::UserOwned);
        }
        if registry.latest_agent_run(agent.id)? != *expected {
            return Err("A newer run changed this agent before automatic reconciliation".into());
        }
        if agent.closed {
            return Ok(Reconciliation::Closed);
        }
        // The run was withdrawn while its provider started. Its dispatcher still
        // owns that startup and wakes the scheduler once it lets go.
        if dispatch
            .as_ref()
            .is_some_and(|claim| claim.run == expected.id)
        {
            return Ok(Reconciliation::Busy);
        }
        if registry.pending_agent_launch(agent.id)?.is_some() {
            return Err("Provider startup ownership remains unconfirmed".into());
        }
        let keep_pane =
            release == AutomationRelease::Fresh && registry.keeps_automation_pane(&agent)?;
        let keep_history = keep_pane
            || (release == AutomationRelease::Fresh
                && agent.spec.surface == Surface::Chat
                && matches!(&agent.session, Some(HostedSession::Chat(_))));
        let stopped = keep_history && registry.agent_process_ended(agent.id)?;
        (agent, keep_pane, keep_history, stopped)
    };
    if let Some(source) = &agent.session {
        let HostedSession::Chat(source) = source else {
            return Err("This agent has no native cleanup contract".into());
        };
        let (handle, reserved, ended) = {
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            // The user took control while this actor's workspace authority
            // was reopening. Do not recycle the firing before that claim can
            // be committed under this same gate.
            #[cfg(target_os = "linux")]
            if deferred_interactive_record(&state, source.id).is_some() {
                return Ok(Reconciliation::Busy);
            }
            // The next run opens a chat to go on in again, so one whose
            // provider ended by itself, or isn't in reach now, is kept as it
            // is, unless it may have ended under this run's prompt.
            let cut_off = expected.state == State::Failed && expected.started_ms.is_some();
            if release == AutomationRelease::Reuse
                && !cut_off
                && (state.chat_availability(source.id) != Availability::Running
                    || state
                        .chats
                        .get(&source.id)
                        .is_some_and(|record| record.handle().lost_helper()))
            {
                return Ok(Reconciliation::Idle);
            }
            let record = state.chats.get(&source.id).filter(|record| {
                HostedSession::Chat(source.clone())
                    .same_process(&HostedSession::Chat(record.session()))
            });
            // A provider from an earlier kernel boot or with a durable stop
            // receipt cannot still own work. Any other needs proof that
            // nothing of it runs, as after a crash that took its helper too.
            let ended = stopped
                || source.proof.as_ref().is_some_and(|proof| {
                    proof.is_complete() && proof.boot_id != state.proof().boot_id
                });
            // Fence any replacement with the same ID before settling its
            // completed execution.
            let reserved = release != AutomationRelease::Reuse
                && state.proof().is_complete()
                && !state.chats.contains_key(&source.id)
                && !state.terminals.contains_key(&source.id)
                && !state.any_live(&[source.id])
                && source
                    .terminal
                    .as_ref()
                    .is_none_or(|terminal| !state.any_live(&[terminal.id]))
                && agent
                    .console
                    .as_ref()
                    .is_none_or(|terminal| !state.any_live(&[terminal.id]))
                && !state.chat_spawning.contains_key(&source.id)
                && !state.chat_handoffs.contains_key(&source.id)
                && !state.native_closing.contains_key(&source.id)
                && !state.native_actor_startups.contains_key(&source.id);
            let handle = record.map(|record| record.handle());
            if reserved {
                state.chat_spawning.insert(source.id, source.clone());
                state
                    .historical_chat_retirements
                    .insert(source.id, source.clone());
                state.inventory_changed();
            }
            (handle, reserved, ended)
        };
        struct HistoricalRetirement<'a>(&'a SharedHost, &'a chat::Session);
        impl Drop for HistoricalRetirement<'_> {
            fn drop(&mut self) {
                let mut state = self.0.lock().unwrap_or_else(|p| p.into_inner());
                if state.historical_chat_retirements.get(&self.1.id) == Some(self.1) {
                    state.historical_chat_retirements.remove(&self.1.id);
                }
                if state.chat_spawning.get(&self.1.id) == Some(self.1) {
                    state.chat_spawning.remove(&self.1.id);
                    state.inventory_changed();
                }
            }
        }
        let reservation = reserved.then(|| HistoricalRetirement(host, source));
        if let Some(reservation) = reservation
            && (ended || super::super::chat::nothing_runs(host, source)?)
        {
            let mut store = registry.lock().unwrap_or_else(|p| p.into_inner());
            if store.latest_agent_run(agent.id)? != *expected {
                return Err(
                    "A newer run changed this agent before automatic reconciliation".into(),
                );
            }
            if store.agent(agent.id)? != agent || store.pending_agent_launch(agent.id)?.is_some() {
                return Err("The historical agent changed before its retirement".into());
            }
            if store.automation_chat_detached(agent.id)? || store.agent_is_interactive(agent.id)? {
                return Ok(Reconciliation::UserOwned);
            }
            // The transaction repeats these fences against the scheduler's
            // independent WAL connection before any authority is revoked.
            if !store.settle_historical_automation(&agent, expected, now(), keep_history)? {
                return Err("The historical agent changed before its retirement".into());
            }
            drop(store);
            super::super::chat::let_go_of_lost(host, source);
            if !keep_history {
                super::super::state::retire_unattached_upgrade_chat(host, source.id);
                super::super::state::retire_recovered_upgrade_chat(host, source.id);
            }
            drop(reservation);
            announce(host, &registry);
            return Ok(if keep_history {
                Reconciliation::Idle
            } else {
                Reconciliation::Closed
            });
        }
        let handle = handle.ok_or(
            "The saved agent is not attached. Open its latest run to restore or close the agent, then retry this action",
        )?;
        let idle_generation = if !handle.is_completed() {
            let snapshot = handle
                .snapshot(None)
                .ok_or("Provider state is unavailable")?;
            if snapshot.ready && snapshot.busy && !snapshot.waiting && snapshot.requests.is_empty()
            {
                if release != AutomationRelease::Fresh || expected.state != State::Succeeded {
                    return Ok(Reconciliation::Busy);
                }
                let execution = host.execution();
                let now = std::time::Instant::now();
                // Perhaps already the turn that reads what a subagent found,
                // which may be the last of them.
                if snapshot
                    .subagents
                    .iter()
                    .any(|agent| agent.background || agent.is_live())
                {
                    execution.expect_last_report(expected.id, now);
                }
                return match execution.turn_after_work(expected.id, now) {
                    Some(held) if lingering(expected.state, held, None) == Lingering::GiveUp => {
                        Err(NOT_IDLE.into())
                    }
                    Some(_) => Ok(Reconciliation::LeftAtWork),
                    None => Ok(Reconciliation::Busy),
                };
            }
            if !snapshot.ready || snapshot.waiting || !snapshot.requests.is_empty() {
                return Err(NOT_IDLE.into());
            }
            // A turn can end with subagents still at work. A removal, or a run
            // they hold for too long, is told of them by the close below.
            if release == AutomationRelease::Fresh && snapshot.holds_work() {
                let live = || snapshot.subagents.iter().filter(|agent| agent.is_live());
                let waiting = live().all(|agent| agent.status == chat::ToolStatus::Waiting);
                let execution = host.execution();
                let (held, waiting) =
                    execution.left_at_work(expected.id, waiting, std::time::Instant::now());
                match lingering(expected.state, held, waiting) {
                    Lingering::Stop if snapshot.capabilities.stop_subagent => {
                        execution
                            .stopped_at_work(expected.id, snapshot.work_hold().subagents().names());
                        let subagents = live().map(|agent| agent.id.clone()).collect();
                        // One may have ended since. Any that goes on is asked
                        // again, until it is given up on.
                        if let Err(error) = stop_subagents(&handle, subagents) {
                            tracing::warn!(run = %expected.id, %error, "a subagent of a run that ended was not stopped");
                        }
                        return Ok(Reconciliation::LeftAtWork);
                    }
                    Lingering::Wait | Lingering::Stop => return Ok(Reconciliation::LeftAtWork),
                    Lingering::GiveUp => {}
                }
            } else if release == AutomationRelease::Fresh
                && expected.state == State::Succeeded
                && host
                    .execution()
                    .quiet_after_work(expected.id, std::time::Instant::now())
                    .is_some_and(|quiet| quiet < LAST_REPORT)
            {
                return Ok(Reconciliation::LeftAtWork);
            }
            Some(snapshot.generation)
        } else if release == AutomationRelease::Reuse {
            return Err("The provider ended and cannot accept another scheduled prompt".into());
        } else {
            None
        };
        if keep_history {
            // The console acknowledges the persisted outcome after printing
            // it. Give an attached worker a bounded chance to flush its
            // result, even while the app window is closed.
            const CONSOLE_OUTPUT_GRACE_MS: u64 = 3_000;
            if agent.console.is_some()
                && expected.finished_ms.is_some_and(|finished| {
                    now() < finished.saturating_add(CONSOLE_OUTPUT_GRACE_MS)
                })
                && host.execution().console_run_read(source.id)
                    != Some((expected.id, expected.revision))
            {
                return Ok(Reconciliation::AwaitingConsoleOutput);
            }
            let detached = super::detached_work_on_close(host, source.id);
            // Output that follows the turn's result, such as its final usage,
            // can advance an idle actor's generation after the snapshot. That
            // closes nothing; retry from a new snapshot, as below.
            if let Some(generation) = idle_generation {
                let stopping =
                    DeliberateClose::record(host, source.id, CloseReason::AutomationRelease)?;
                let stopped = handle.try_close_if_idle_for_resume(generation, detached);
                drop(stopping);
                match stopped? {
                    crate::chat::runtime::IdleCloseOutcome::Granted => {}
                    crate::chat::runtime::IdleCloseOutcome::Changed
                    | crate::chat::runtime::IdleCloseOutcome::Unready => {
                        return Ok(Reconciliation::Busy);
                    }
                }
            }
            super::super::chat::settle_fresh_automation(
                host,
                &agent,
                expected.id,
                source,
                &handle,
            )?;
            if !keep_pane {
                // History reopens from the saved conversation. A background
                // run has no pane that needs the resident final snapshot.
                drop(super::super::chat::detach_stopped_automation_chats(
                    host,
                    std::slice::from_ref(source),
                ));
            }
            return Ok(Reconciliation::Idle);
        }
        if release == AutomationRelease::Reuse {
            return Ok(Reconciliation::Idle);
        }
        // Only a running conversation is recorded: one already stopped was
        // not stopped here.
        let closing = idle_generation
            .map(|_| DeliberateClose::record(host, source.id, CloseReason::AutomationRelease))
            .transpose()?;
        if let Some(generation) = idle_generation {
            // An automation nobody took part in leaves nothing running.
            handle.decide_detached_work(super::detached_work_on_close(host, source.id));
            match handle.try_close_if_idle(generation)? {
                crate::chat::runtime::IdleCloseOutcome::Granted => {}
                crate::chat::runtime::IdleCloseOutcome::Changed
                | crate::chat::runtime::IdleCloseOutcome::Unready => {
                    return Ok(Reconciliation::Busy);
                }
            }
        }
        let closed = super::super::chat::process(
            host,
            EXECUTION_CLIENT,
            ClientRequest::ChatClose { chat_id: source.id },
        );
        drop(closing);
        closed.map_err(|error| error.message)?;
    } else if release == AutomationRelease::Reuse {
        // A conclusive pre-provider failure has nothing to reuse. Retire only
        // its exact empty dispatch, so normal scheduler release can clear the
        // reusable slot without replaying the failed run. Pending or uncertain
        // startup still refuses above and the write transaction repeats every
        // ownership/run predicate before publishing the ordinary retirement.
        registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .close_unstarted_automation_agent(&agent, expected)?;
        announce(host, &registry);
        return Ok(Reconciliation::Closed);
    }
    registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .close_agent(&agent.origin, agent.id)?;
    announce(host, &registry);
    Ok(Reconciliation::Closed)
}

/// Explicit scheduler cancellation targets a provider-confirmed RunId, never
/// whichever turn happens to be active when its interrupt reaches the actor.
#[cfg(test)]
pub(in crate::host) fn cancel_agent_run(host: &SharedHost, expected: &Run) -> Result<(), String> {
    let control = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .control_gate
        .clone();
    let _control = control.shared();
    cancel_agent_run_under_control(host, expected)
}

/// The RPC dispatcher already holds shared control admission. Do not acquire it
/// again: a waiting shutdown makes a recursive shared acquisition deadlock.
pub(in crate::host) fn cancel_agent_run_under_control(
    host: &SharedHost,
    expected: &Run,
) -> Result<(), String> {
    super::super::client::ensure_control_open(host).map_err(|error| error.message)?;
    let gate = agent_gate(host, expected.agent);
    let mut dispatch = gate.lock().unwrap_or_else(|p| p.into_inner());
    let registry = registry(host)?;
    let agent = {
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        let agent = registry.agent(expected.agent)?;
        if agent.closed
            || !matches!(agent.origin, Origin::Automation { .. })
            || registry.automation_chat_detached(agent.id)?
            || registry.agent_is_interactive(agent.id)?
        {
            return Err("This automation no longer owns the provider controls".into());
        }
        if registry.latest_agent_run(agent.id)? != *expected || expected.state.is_terminal() {
            return Err("The requested active run changed before cancellation".into());
        }
        agent
    };
    if withdraw_undelivered(host, &mut dispatch, Some(expected.id))? {
        return Ok(());
    }
    let waits = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .agent_run_is_queued(expected.id)?;
    if waits {
        super::keep_cut_turn(host, &registry, expected.id);
        // No provider has it: it waits to start, or to go on. It ends before
        // the courier hears of it, which would end it as what stopped it did.
        if !finish_failure_registry(
            &registry,
            expected.id,
            State::Cancelled,
            "Cancelled while it waited".into(),
        ) {
            return Err("The requested active run changed before cancellation".into());
        }
        if let Some(HostedSession::Chat(source)) = &agent.session {
            super::continuation::interrupted(host, source.id);
        }
        announce(host, &registry);
        return Ok(());
    }
    let Some(HostedSession::Chat(source)) = agent.session else {
        return Err("This accepted run has no provider-confirmed actor to interrupt".into());
    };
    let handle = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        #[cfg(target_os = "linux")]
        if deferred_interactive_record(&state, source.id).is_some() {
            return Err("The user has taken control of the provider".into());
        }
        state
            .chats
            .get(&source.id)
            .filter(|record| {
                HostedSession::Chat(source.clone())
                    .same_process(&HostedSession::Chat(record.session()))
            })
            .map(|record| record.handle())
            .ok_or("The exact provider ownership is unavailable for cancellation")?
    };
    crate::host::unfinished::stopping(host, Some(source.id), &handle, || {
        handle.interrupt_run(expected.id)
    })
    .map_err(String::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_run_left_at_work_is_waited_for_stopped_or_told_of() {
        let hours = |hours: f32| Duration::from_secs_f32(hours * 3600.0);
        for (ended, held, waiting, then) in [
            (State::Succeeded, 5.0, None, Lingering::Wait),
            (State::Succeeded, 6.0, None, Lingering::GiveUp),
            // One that only waits may do so for ever, as on a server.
            (State::Succeeded, 2.0, Some(0.0), Lingering::Wait),
            (State::Succeeded, 7.0, Some(1.0), Lingering::Stop),
            (State::Succeeded, 1.5, Some(1.5), Lingering::GiveUp),
            (State::Cancelled, 0.0, None, Lingering::Stop),
            (State::Failed, 0.0, Some(0.0), Lingering::Stop),
            (State::Cancelled, 0.5, None, Lingering::GiveUp),
        ] {
            assert_eq!(
                lingering(ended, hours(held), waiting.map(hours)),
                then,
                "{ended:?} {held} {waiting:?}"
            );
        }
    }
}
