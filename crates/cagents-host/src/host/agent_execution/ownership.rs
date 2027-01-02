//! Serialize automatic cleanup with interactive ownership changes.
//! Answering a request that can grant the agent something is not: an owner
//! whose approvals are limited relies on a person to give that answer.
use super::*;
use crate::chat::failure::delivery;
use crate::host::{
    chat::Availability,
    model::{Did, Widening},
    state::DeliberateClose,
};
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
    /// The provider exited in the middle of this run and of the one before it,
    /// in a chat that the next run would go on in. The chat is left as it is.
    ExitedAgain,
}

/// Why an agent that another agent gave more than its owner could have takes
/// nothing from that owner. The owner also reads it where its own approvals
/// can't be told, so it doesn't say which of the two are wider. An agent of a
/// provider that keeps the mode it started in has none for the person to
/// choose, so there the owner is only told to start another.
pub(super) fn widened(provider: crate::agent::Provider) -> String {
    let mut said = String::from(
        "An agent with Full approvals gave this agent approvals that yours aren't known to cover, so it takes no more prompts or answers from you. Start another with `cagents agent spawn`",
    );
    if super::continuation::changes_modes(provider) {
        said.push_str(", or ask the person to choose this one's permission mode in its pane, after which it takes your prompts again");
    }
    said
}

/// Whether another agent gave the agent `id` more than one under `ceiling`
/// could have. The caller doesn't hold the registry's lock.
pub(super) fn widened_past(
    host: &SharedHost,
    id: AgentId,
    provider: crate::agent::Provider,
    ceiling: &crate::agent_execution::permission::Ceiling,
) -> Result<bool, String> {
    let widening = registry(host)?
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .agent_widening(id)?;
    Ok(widening.is_some_and(|widening| !widening.within(provider, ceiling)))
}

/// Refuses a caller under `ceiling` a prompt to the agent `id` where another
/// agent gave that one more than the caller could now. Nothing limits the
/// person, and what the agent has waiting stays as it is. Read under the lock
/// that accepts the prompt, so that nothing is given in between.
pub(in crate::host) fn refuse_widened(
    registry: &Registry,
    ceiling: Option<&crate::agent_execution::permission::Ceiling>,
    id: AgentId,
) -> Result<(), String> {
    let Some(ceiling) = ceiling else {
        return Ok(());
    };
    let Some(widening) = registry.agent_widening(id)? else {
        return Ok(());
    };
    let provider = registry.agent(id)?.spec.provider;
    if widening.within(provider, ceiling) {
        return Ok(());
    }
    Err(widened(provider))
}

/// What answering `request` with `choice` and `answers` lets an agent of
/// `provider` do past that request. A refusal gives nothing, however long it
/// lasts. An ACP agent words its own, so one of its that lasts isn't told from
/// a yes and counts as one.
pub(super) fn widening(
    provider: crate::agent::Provider,
    request: &chat::Request,
    choice: &chat::Choice,
    answers: &[chat::Answer],
) -> Option<Widening> {
    let refuses = request.declined_by(choice) == Some(true)
        || (provider == crate::agent::Provider::Codex
            && choice.label.starts_with(chat::DENY_AND_REMEMBER));
    if refuses || !answer_grants(provider, request.kind) {
        return None;
    }
    if request.kind == chat::RequestKind::Plan {
        return chat::plan_approval_mode(&choice.id).map(|mode| Widening::Mode(mode.to_owned()));
    }
    let lasts = answer_lasts(request, choice)
        || crate::automations::prompts::lasting_choice(request, answers).is_some();
    lasts.then_some(Widening::Lasting)
}

/// Runs `answer`, by which an agent that doesn't own `agent` gives it `given`.
/// That is kept first, so that no prompt of the owner's comes between, and
/// taken back if the answer surely wasn't given. The caller holds the agent's
/// gate, and neither the host's nor the registry's lock.
pub(super) fn widen(
    host: &SharedHost,
    agent: &Agent,
    given: Widening,
    answer: impl FnOnce() -> Result<(), Rejection>,
) -> Result<(), Rejection> {
    if !matches!(agent.origin, Origin::Child { .. }) {
        return answer();
    }
    let registry = registry(host).map_err(Rejection::Refused)?;
    let keep = |widening: Option<&Widening>| {
        registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .set_agent_widening(agent.id, widening)
    };
    let before = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .agent_widening(agent.id)
        .map_err(Rejection::Refused)?;
    // Until the answer is known to have been given, the agent may have either
    // of two modes, so only an owner that may give any goes on.
    let meanwhile = match &before {
        Some(before) if *before != given => Widening::Lasting,
        _ => given.clone(),
    };
    keep(Some(&meanwhile)).map_err(Rejection::Refused)?;
    let answered = answer();
    let settled = match &answered {
        // Another mode takes away nothing that lasts.
        Ok(()) if before == Some(Widening::Lasting) => before,
        Ok(()) => Some(given),
        Err(Rejection::Refused(reason)) if reason != chat::runtime::ALREADY_TAKEN => before,
        Err(_) => return answered,
    };
    if settled.as_ref() != Some(&meanwhile)
        && let Err(error) = keep(settled.as_ref())
    {
        tracing::warn!(agent = %agent.id, %error, "an agent keeps more than it was given on record");
    }
    answered
}

/// The person chose the permission mode of the agent `id`, which settles what
/// its owner may direct. Where that can't be kept, the owner stays refused.
pub(super) fn person_chose_mode(registry: &SharedRegistry, id: AgentId) {
    let cleared = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .set_agent_widening(id, None);
    if let Err(error) = cleared {
        tracing::warn!(agent = %id, %error, "cannot give an agent back to its owner");
    }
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

/// Runs `apply`, a person's `request`, once they direct the agent it operates,
/// unless `came_late` says, when nothing else can give the agent work, that
/// the request was for what is over by now. It is then done, and leaves the
/// agent, its owner and what waits as they are. `came_late` is told whether a
/// run waits for its provider to take a prompt.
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
    // Operating a cagents agent from its conversation takes it over from its
    // owner and records the person as having done so. An agent's connection
    // doesn't, whatever its approvals: the owner keeps the agent's controls.
    if claims && super::terminals::acting_for(host, client).is_some() {
        return Err(ProtocolError::new(
            ProtocolErrorCode::PermissionDenied,
            super::terminals::Guardrail::AgentTakeover.refusal(),
            false,
        ));
    }
    // Asking the provider something leaves the agent, and a run of its that
    // waits for usage, to its owner.
    let claims = claims
        && !matches!(
            &request,
            ClientRequest::ChatCommand { command, .. } | ClientRequest::ChatDeliver { command, .. }
                if command.only_asks(agent.spec.provider)
        );
    // Answering what an automation's run asks is what the person was asked for.
    // The conversation stays the automation's, whose next run may go on with
    // it, until they send a message of their own.
    let answers = answers_request(&request) && matches!(agent.origin, Origin::Automation { .. });
    let claims = claims
        && !(answers
            && !registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .automation_chat_detached(agent.id)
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
        let withdraws = dispatch.is_some()
            && matches!(
                &request,
                ClientRequest::ChatCommand {
                    command: Command::Interrupt,
                    ..
                }
            );
        if withdraws {
            // The person stops the run itself, so not even an answer its
            // provider saved is how it ends.
            keep_cut_turn_of(host, &registry, agent.id);
        }
        if claim_from_owner(host, &registry, &agent, kept_chat::did(&request), None)
            .map_err(unavailable)?
        {
            announce(host, &registry);
        }
        // Stopping a run whose provider is still starting withdraws its prompt;
        // otherwise its dispatcher would deliver it once the provider is ready.
        // The provider has no turn yet, so the interrupt stops there. That the
        // person stopped it is noted first: a message the withdrawn run was
        // made of goes back to the courier.
        if withdraws {
            super::continuation::interrupted(host, id);
            withdraw_undelivered(host, &mut dispatch, None).map_err(unavailable)?;
            return Ok(ServerResponse::Accepted.into());
        }
        if matches!(
            &request,
            ClientRequest::ChatCommand {
                command: Command::SetPermissionMode { .. },
                ..
            } | ClientRequest::ChatDeliver {
                command: Command::SetPermissionMode { .. },
                ..
            }
        ) {
            let applied = apply(request)?;
            person_chose_mode(&registry, agent.id);
            return Ok(applied);
        }
    } else if answers
        && let ClientRequest::ChatCommand { command, .. }
        | ClientRequest::ChatDeliver { command, .. } = &request
        && host
            .chat_presentation()
            .stream(id)
            .map(|stream| stream.lock().handle.clone())
            .is_none_or(|handle| allows_more(&handle, command))
    {
        // What they allow past this request is for this run, and noted before
        // they do.
        kept_chat::note_use(host, &registry, &agent, Did::Allowed, None).map_err(unavailable)?;
    }
    apply(request)
}

/// Takes the agent whose conversation `chat` is, if it is one's, over from its
/// owner, as a message the person sends it does.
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
    if super::terminals::acting_for(host, client).is_some() {
        return Err(ProtocolError::new(
            ProtocolErrorCode::PermissionDenied,
            super::terminals::Guardrail::AgentTakeover.refusal(),
            false,
        ));
    }
    let gate = agent_gate(host, bound.id);
    let _dispatch = gate.lock().unwrap_or_else(|p| p.into_inner());
    // Read under the gate: an adoption may have moved the agent since.
    let Some(agent) = agent()?.filter(|agent| agent.id == bound.id) else {
        return Err(unavailable(delivery::UNFOLLOWED_RESTART.into()));
    };
    if claim_from_owner(host, &registry, &agent, Did::Allowed, None).map_err(unavailable)? {
        announce(host, &registry);
    }
    Ok(())
}

/// Lets the person who operates the conversation of `agent` direct it, and says
/// whether that changed whose it is or where it shows. One that an automation
/// goes on in from run to run stays with it all the same. Requires the agent's
/// gate, and neither the host's nor the registry's lock. They are about to have
/// done what `did` says, and `before` is what it ran with before they first did
/// anything, where that was read already.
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
    did: Did,
    before: Option<crate::host::model::RanWith>,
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
                let _ = settle_cut_turn(host, registry, run, chat, turn);
            }
        }
        Ok(None) => {}
        Err(error) => {
            tracing::warn!(agent = %agent.id, %error, "cannot find a run that was cut off");
        }
    }
    let before = match before {
        Some(before) => before,
        None => kept_chat::before_use(host, registry, agent)?,
    };
    registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .claim_chat_interaction(agent, did, &before, now())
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

/// Whether `command` answers a request of the chat of `handle` with more than
/// it asks, for which the process then keeps it. One that isn't found counts.
pub(in crate::host) fn allows_more(handle: &chat::runtime::Handle, command: &Command) -> bool {
    // Revising a plan refuses it, and a sandbox request allows one command.
    let Command::Answer {
        request_id, action, ..
    } = command
    else {
        return false;
    };
    if answers_sandbox_request(command) {
        return false;
    }
    refresh_retained_requests(handle);
    handle
        .requests()
        .iter()
        .find(|request| request.id == *request_id)
        .is_none_or(|request| answer_widens(request, action))
}

#[cfg(target_os = "linux")]
pub(in crate::host) fn claims_deferred_interaction(
    host: &SharedHost,
    handle: &chat::runtime::Handle,
    provider: crate::agent::Provider,
    command: &Command,
) -> bool {
    chat_command_takes_control(host, command)
        && !command.only_asks(provider)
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

/// Whether a person used the attached process of conversation `id`, if only to
/// allow it something that lasts, which its agent doesn't record yet.
#[cfg(target_os = "linux")]
pub(super) fn deferred_use(state: &HostState, id: TerminalId) -> bool {
    deferred_interactive_record(state, id).is_some()
        || state.chats.get(&id).is_some_and(|record| {
            record.session().proof.as_ref() == Some(state.proof())
                && state
                    .workspace_deferred_use
                    .get(&id)
                    .is_some_and(|(used, _)| *used == record.execution_instance())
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
    // The next run opens the chat again, once its provider is proved gone.
    let exited = release == AutomationRelease::Reuse && expected.provider_exit().is_some();
    // A run given up with nothing sent.
    let unsent = expected.state == State::Failed && expected.started_ms.is_none();
    let (agent, keep_pane, keep_history, stopped, used) = {
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        let agent = registry.agent(expected.agent)?;
        if !matches!(agent.origin, Origin::Automation { .. }) {
            return Err("Automatic cleanup requires an automation-owned agent".into());
        }
        // A person may use the chat that the next run goes on in, which is let
        // go of whatever they are at.
        let used = release == AutomationRelease::Reuse && registry.person_uses_kept_chat(&agent)?;
        if !agent.closed
            && !used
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
        // Going on would perhaps end every later run the same way.
        if exited && registry.provider_exited_before(expected)? {
            return Ok(Reconciliation::ExitedAgain);
        }
        let may_be_fresh =
            release == AutomationRelease::Fresh || (release == AutomationRelease::Reuse && unsent);
        let keep_pane = may_be_fresh && registry.keeps_automation_pane(&agent)?;
        let keep_history = keep_pane
            || (may_be_fresh
                && agent.spec.surface == Surface::Chat
                && matches!(&agent.session, Some(HostedSession::Chat(_))));
        let stopped = (keep_history || exited) && registry.agent_process_ended(agent.id)?;
        (agent, keep_pane, keep_history, stopped, used)
    };
    if let Some(source) = &agent.session {
        let HostedSession::Chat(source) = source else {
            return Err("This agent has no native cleanup contract".into());
        };
        let (release, handle, reserved, ended) = {
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            // The user took control while this actor's workspace authority
            // was reopening. Do not recycle the firing before that claim can
            // be committed under this same gate.
            #[cfg(target_os = "linux")]
            if deferred_use(&state, source.id) {
                return Ok(Reconciliation::Busy);
            }
            // Settled before, by an earlier try or as this daemon started.
            if exited && stopped {
                return Ok(Reconciliation::Idle);
            }
            // The next run opens it again before it goes on there, so nothing
            // is held for the person's turn or for a process that ended. How
            // the run's own process ended is still settled below.
            if used && (!exited || state.chat_availability(source.id) == Availability::Running) {
                return Ok(Reconciliation::Idle);
            }
            // Where the chat of a run given up unsent still isn't open, it
            // can't be opened again: the next run starts a new one.
            let release = if release == AutomationRelease::Reuse
                && unsent
                && matches!(
                    state.chat_availability(source.id),
                    Availability::Parked | Availability::Exited
                ) {
                AutomationRelease::Fresh
            } else {
                release
            };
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
            // A window reading its saved history has no process to let go of,
            // and keeps its page.
            let record = state.chats.get(&source.id).filter(|record| {
                !record.handle().is_read_only_history()
                    && HostedSession::Chat(source.clone())
                        .same_process(&HostedSession::Chat(record.session()))
            });
            // The chat, or a page of its history, is still opening, and what
            // it opens as decides how this is settled.
            if record.is_none() && state.chat_spawning.contains_key(&source.id) {
                return Ok(Reconciliation::Busy);
            }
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
                && !state.hosts_chat(source.id)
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
            (release, handle, reserved, ended)
        };
        let keep_history = keep_history && release == AutomationRelease::Fresh;
        struct HistoricalRetirement<'a>(&'a SharedHost, &'a chat::Session);
        impl Drop for HistoricalRetirement<'_> {
            fn drop(&mut self) {
                let mut state = self.0.lock().unwrap_or_else(|p| p.into_inner());
                if state.historical_chat_retirements.get(&self.1.id) == Some(self.1) {
                    state.historical_chat_retirements.remove(&self.1.id);
                }
                if state.clear_chat_reservation(self.1) {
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
        // The console acknowledges the persisted outcome after printing
        // it. Give an attached worker a bounded chance to flush its
        // result, even while the app window is closed.
        let console_prints = || {
            const CONSOLE_OUTPUT_GRACE_MS: u64 = 3_000;
            agent.console.is_some()
                && expected.finished_ms.is_some_and(|finished| {
                    now() < finished.saturating_add(CONSOLE_OUTPUT_GRACE_MS)
                })
                && host.execution().console_run_read(source.id)
                    != Some((expected.id, expected.revision))
        };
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
        } else if exited && !handle.lost_helper() {
            if console_prints() {
                return Ok(Reconciliation::AwaitingConsoleOutput);
            }
            super::super::chat::settle_exited_automation(host, source, &handle)?;
            return Ok(Reconciliation::Idle);
        } else if release == AutomationRelease::Reuse {
            return Err("The provider ended and cannot accept another scheduled prompt".into());
        } else {
            None
        };
        if keep_history {
            if console_prints() {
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
                && !registry.automation_keeps_chat(&agent)?
        {
            return Err("This automation no longer owns the provider controls".into());
        }
        if registry.latest_agent_run(agent.id)? != *expected || expected.state.is_terminal() {
            return Err("The requested active run changed before cancellation".into());
        }
        agent
    };
    stop_run(
        host,
        &registry,
        &mut dispatch,
        agent,
        expected.id,
        StopCaller::Scheduler,
        || {},
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StopCaller {
    Scheduler,
    Person,
}

/// The person stops the run that was cut off in `chat`, or that the agent there
/// waits to go on with, whoever started the agent. False where none matches.
/// The caller holds shared control admission.
pub(super) fn stop_cut_run(host: &SharedHost, chat: TerminalId) -> Result<bool, String> {
    let registry = registry(host)?;
    let hosted_conversation = host.chat_presentation().stream(chat).and_then(|stream| {
        let guard = stream.lock();
        let provider = guard.session.launch.provider;
        let conversation = guard
            .handle
            .session_id()
            .or_else(|| guard.session.launch.session_id.clone())?;
        Some((provider, conversation))
    });
    let cut = {
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        let cuts = registry.cut_off_runs_active()?;
        find_cut_run(&registry, cuts, chat, hosted_conversation.as_ref())?
    };
    let Some(cut) = cut else {
        return Ok(false);
    };
    let gate = agent_gate(host, cut.agent.id);
    let mut dispatch = gate.lock().unwrap_or_else(|p| p.into_inner());
    let (terminal, agent) = {
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        let terminal = registry.agent_run(cut.run)?.state.is_terminal();
        // It can be in another process by now.
        let agent = registry.agent(cut.agent.id)?;
        (terminal, agent)
    };
    let target = match &agent.session {
        Some(HostedSession::Chat(session)) => session.id,
        _ => chat,
    };
    let mut sessions = Vec::with_capacity(3);
    for id in [target, chat, cut.session] {
        if !sessions.contains(&id) {
            sessions.push(id);
        }
    }
    let persist_stop = || {
        // Persist that the person stopped what was cut off before cancelling or
        // interrupting the run, so a crash right after never leaves it cut off
        // or unhalted.
        for &id in &sessions {
            crate::host::unfinished::interrupted(host, id, crate::host::unfinished::Who::Person);
        }
        if let Some(unfinished) = host.services().unfinished() {
            unfinished.stopped_after_cut(host, &sessions);
        }
    };
    let interrupt_continuations = || {
        for &id in &sessions {
            super::continuation::interrupted(host, id);
        }
    };
    if terminal {
        persist_stop();
        interrupt_continuations();
        return Ok(true);
    }
    stop_run(
        host,
        &registry,
        &mut dispatch,
        agent,
        cut.run,
        StopCaller::Person,
        persist_stop,
    )?;
    interrupt_continuations();
    Ok(true)
}

fn find_cut_run(
    registry: &Registry,
    mut cuts: Vec<crate::host::model::CutRun>,
    chat: TerminalId,
    hosted_conversation: Option<&(crate::agent::Provider, String)>,
) -> Result<Option<crate::host::model::CutRun>, String> {
    if let Some(index) = cuts
        .iter()
        .position(|cut| cut.session == chat || cut.chat().is_some_and(|now| now.id == chat))
    {
        return Ok(Some(cuts.swap_remove(index)));
    }
    if cuts.is_empty() {
        return Ok(None);
    }
    let saved_conversation = if hosted_conversation.is_none() {
        registry.chat_pane_descriptor(chat)?.and_then(|session| {
            let conversation = session.launch.session_id?;
            Some((session.launch.provider, conversation))
        })
    } else {
        None
    };
    let conversation = hosted_conversation.or(saved_conversation.as_ref());
    let chat_lineage = registry.session_lineage(chat)?.unwrap_or(Lineage(chat));
    for cut in cuts {
        let same_conversation = conversation.is_some_and(|(provider, id)| {
            cut.chat().is_some_and(|now| {
                now.launch.provider == *provider
                    && now.launch.session_id.as_deref() == Some(id.as_str())
            })
        });
        if same_conversation {
            return Ok(Some(cut));
        }
        let same_session_lineage = registry
            .session_lineage(cut.session)?
            .unwrap_or(Lineage(cut.session))
            == chat_lineage;
        let same_now_lineage = match cut.chat() {
            Some(now) if now.id != cut.session => {
                registry.session_lineage(now.id)?.unwrap_or(Lineage(now.id)) == chat_lineage
            }
            _ => false,
        };
        if same_session_lineage || same_now_lineage {
            return Ok(Some(cut));
        }
    }
    Ok(None)
}

/// Stops `run`, the one `agent` has or waits to go on with. Requires the
/// agent's gate, whose value `dispatch` is. `before_stop` runs once the stop
/// target is resolved and right before the run is cancelled or interrupted.
fn stop_run(
    host: &SharedHost,
    registry: &SharedRegistry,
    dispatch: &mut Option<Undelivered>,
    agent: Agent,
    run: RunId,
    caller: StopCaller,
    before_stop: impl FnOnce(),
) -> Result<(), String> {
    let by_person = caller == StopCaller::Person;
    if dispatch.as_ref().is_some_and(|claim| claim.run == run) {
        before_stop();
        withdraw_undelivered(host, dispatch, Some(run))?;
        return Ok(());
    }
    let waits = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .agent_run_is_queued(run)?;
    if waits {
        before_stop();
        super::keep_cut_turn(host, registry, run);
        // No provider has it: it waits to start, or to go on. It ends before
        // the courier hears of it, which would end it as what stopped it did.
        if !finish_failure_registry(
            registry,
            run,
            State::Cancelled,
            "Cancelled while it waited".into(),
            None,
        ) {
            if by_person
                && registry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .agent_run(run)?
                    .state
                    .is_terminal()
            {
                return Ok(());
            }
            return Err("The requested active run changed before cancellation".into());
        }
        if let Some(HostedSession::Chat(source)) = &agent.session {
            super::continuation::interrupted(host, source.id);
        }
        announce(host, registry);
        return Ok(());
    }
    let Some(HostedSession::Chat(source)) = agent.session else {
        return Err("This accepted run has no provider-confirmed actor to interrupt".into());
    };
    let handle = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        #[cfg(target_os = "linux")]
        if !by_person && deferred_interactive_record(&state, source.id).is_some() {
            return Err("The user has taken control of the provider".into());
        }
        state
            .chats
            .get(&source.id)
            .filter(|record| {
                let handle = record.handle();
                if handle.is_read_only_history() {
                    return false;
                }
                let hosted = record.session();
                if crate::agent_execution::same_chat_process(&source, &hosted) {
                    return true;
                }
                if !by_person || handle.is_completed() {
                    return false;
                }
                let hosted_conversation = handle.session_id().or(hosted.launch.session_id);
                source.launch.provider == hosted.launch.provider
                    && source.launch.session_id.is_some()
                    && source.launch.session_id == hosted_conversation
            })
            .map(|record| record.handle())
            .ok_or("The exact provider ownership is unavailable for cancellation")?
    };
    before_stop();
    if by_person {
        super::forgo_continuations(host, registry, agent.id)?;
        if handle.is_completed() {
            crate::host::unfinished::ask_agent_to_stop(host, source.id, true);
            return Ok(());
        }
    }
    crate::host::unfinished::stopping(host, Some(source.id), &handle, || {
        // An automation's run cancelled through its management could be
        // anyone's stop.
        if !by_person {
            return handle.interrupt_run(run, None);
        }
        let by = Some(chat::StopCause::Person);
        match handle.interrupt_owned(Some(run), true, by.clone()) {
            Err(chat::runtime::Rejection::Refused(error))
                if error == chat::runtime::RUN_NO_LONGER_ACTIVE =>
            {
                if handle.is_completed()
                    || handle.is_idle()
                    || registry
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .agent_run(run)
                        .is_ok_and(|current| current.state.is_terminal())
                {
                    Ok(())
                } else {
                    handle.interrupt_owned(None, true, by)
                }
            }
            result => result,
        }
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

    struct CutFixture {
        host: SharedHost,
        agent_id: AgentId,
        run_id: RunId,
        chat_id: TerminalId,
        registry_path: std::path::PathBuf,
        chats_path: std::path::PathBuf,
        _writer: crate::host::unfinished::Writer,
        _directory: tempfile::TempDir,
    }

    fn cut_off_run_fixture(claim_again: bool) -> CutFixture {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_path_buf();
        let registry_path = root.join("registry.sqlite3");
        let chats_path = root.join("chats.sqlite3");
        let mut registry = crate::host::model::Registry::at(&registry_path).unwrap();
        registry
            .apply(&crate::workspace_model::ModelEdit::OpenProject {
                repository: root.clone(),
                name: "Fixture".into(),
                kind: crate::model::ProjectKind::Folder,
            })
            .unwrap();
        let accepted = registry
            .submit_agent(
                &Origin::User,
                &crate::agent_execution::Submit {
                    name: None,
                    destination: crate::agent_execution::Destination::New(
                        crate::agent_execution::Spec {
                            provider: crate::agent::Provider::Claude,
                            account: None,
                            target: crate::agent_execution::Target {
                                repository: root.clone(),
                                directory: root.clone(),
                                placement: None,
                            },
                            surface: crate::agent_execution::Surface::Chat,
                            model: None,
                            permission_mode: None,
                            reasoning_effort: None,
                        },
                    ),
                    prompt: "Work".into(),
                    idempotency_key: "cut-run".into(),
                },
                1,
            )
            .unwrap();
        let chat_id = TerminalId::new();
        let session = crate::chat::Session {
            id: chat_id,
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Claude,
                recipe: crate::model::LaunchRecipe::shell(root).unwrap(),
                session_id: Some("conversation".into()),
                draft_model: None,
            },
            proof: None,
            terminal: None,
            owned_codex_listener: None,
            native_continuity: Default::default(),
        };
        assert!(registry.claim_agent_dispatch(&accepted, 1).unwrap());
        registry
            .bind_agent(
                accepted.agent.id,
                None,
                HostedSession::Chat(session.clone()),
            )
            .unwrap();
        registry
            .update_agent_run(
                accepted.run.id,
                accepted.run.revision,
                Update::Started {
                    provider_key: "turn".into(),
                },
                2,
            )
            .unwrap();
        assert_eq!(registry.cut_off_agent_runs(3, |_| false).unwrap(), 1);
        if claim_again {
            let current = crate::agent_execution::Accepted {
                agent: registry.agent(accepted.agent.id).unwrap(),
                run: registry.agent_run(accepted.run.id).unwrap(),
                created: true,
            };
            assert!(registry.claim_agent_dispatch(&current, 4).unwrap());
        }
        let host = crate::host::service::test_host();
        let (unfinished, writer) = crate::host::unfinished::Handle::at(&chats_path).unwrap();
        host.services().set_unfinished(Some(unfinished.clone()));
        crate::host::unfinished::activity(&host, &session, crate::agent::ActivityState::Working);
        crate::host::unfinished::restored(&host);
        unfinished.keep();
        host.services()
            .set_execution_registry(Some(std::sync::Arc::new(std::sync::Mutex::new(registry))));
        CutFixture {
            host,
            agent_id: accepted.agent.id,
            run_id: accepted.run.id,
            chat_id,
            registry_path,
            chats_path,
            _writer: writer,
            _directory: directory,
        }
    }

    struct LiveCutAdapter {
        busy: bool,
        interrupted: Arc<std::sync::atomic::AtomicBool>,
    }

    impl chat::protocol::Adapter for LiveCutAdapter {
        fn initialize(&mut self) -> Result<chat::protocol::Step, String> {
            let mut events = vec![chat::Event::Ready(true)];
            if self.busy {
                events.push(chat::Event::Status {
                    busy: true,
                    detail: "Working".into(),
                });
            }
            Ok(chat::protocol::Step {
                events,
                ..Default::default()
            })
        }

        fn command(&mut self, command: Command) -> Result<chat::protocol::Step, String> {
            let mut events = Vec::new();
            if matches!(command, Command::Interrupt) {
                self.interrupted
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                events.push(chat::Event::Status {
                    busy: false,
                    detail: "Stopped".into(),
                });
            }
            Ok(chat::protocol::Step {
                events,
                ..Default::default()
            })
        }

        fn receive(&mut self, _: serde_json::Value) -> Result<chat::protocol::Step, String> {
            Ok(Default::default())
        }
    }

    fn start_live_chat(
        host: &SharedHost,
        directory: &std::path::Path,
        conversation: &str,
        busy: bool,
    ) -> (
        chat::Session,
        chat::runtime::Handle,
        uuid::Uuid,
        Arc<std::sync::atomic::AtomicBool>,
    ) {
        let mut recipe = crate::model::LaunchRecipe::shell(directory.to_path_buf()).unwrap();
        recipe.program = "/bin/cat".into();
        recipe.arguments.clear();
        let spec = chat::protocol::ProcessSpec::from(&recipe);
        let interrupted = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut adapter = LiveCutAdapter {
            busy,
            interrupted: Arc::clone(&interrupted),
        };
        let mut initial = chat::protocol::Adapter::initialize(&mut adapter).unwrap();
        let store = chat::runtime::preflight(&spec, &mut initial).unwrap();
        let handle = chat::runtime::Handle::start(
            spec,
            Box::new(adapter),
            initial,
            store,
            Some(conversation.to_owned()),
            |_| {},
        )
        .unwrap();
        let deadline = Instant::now() + crate::test_timing::EVENTUALLY;
        while !handle
            .snapshot(None)
            .is_some_and(|shown| shown.ready && shown.busy == busy)
        {
            assert!(
                Instant::now() < deadline,
                "test provider never reached expected state"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let session = chat::Session {
            id: TerminalId::new(),
            launch: chat::Launch {
                provider: crate::agent::Provider::Claude,
                recipe,
                session_id: Some(conversation.to_owned()),
                draft_model: None,
            },
            proof: Some(host.lock().unwrap().proof().clone()),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: Default::default(),
        };
        let instance = uuid::Uuid::new_v4();
        let stream = crate::host::chat::presentation::ChatStream::shared(
            handle.clone(),
            instance,
            &session,
            [(EXECUTION_CLIENT, false)].into(),
            Default::default(),
        );
        host.lock().unwrap().chats.insert(
            session.id,
            crate::host::chat::Record {
                console_recipe: None,
                paired_terminal: None,
                source_process: None,
                completion_observed: false,
                stream,
            },
        );
        (session, handle, instance, interrupted)
    }

    /// Stopping a cut-off run persists settled and halted to disk before
    /// cancelling the run in the registry, and leaves them untouched when
    /// ownership pre-checks refuse the stop.
    #[test]
    fn stop_cut_run_persists_before_cancel_and_preserves_state_on_refusal() {
        use crate::host::unfinished::tests::on_disk;

        // Abort the cancel UPDATE in the registry: chats.sqlite3 already has
        // both `halted` and `settled` flushed to disk before cancel ran.
        let fixture = cut_off_run_fixture(false);
        assert_eq!(
            on_disk(&fixture.chats_path, "unfinished WHERE state = 'cut_off'"),
            1
        );
        assert_eq!(on_disk(&fixture.chats_path, "halted"), 0);
        let observer = rusqlite::Connection::open(&fixture.registry_path).unwrap();
        observer
            .execute_batch(
                "CREATE TRIGGER fail_cancel BEFORE UPDATE OF state ON agent_runs
                 WHEN NEW.state = 'cancelled' BEGIN
                     SELECT RAISE(ABORT, 'simulated failure before cancel');
                 END;",
            )
            .unwrap();
        assert!(stop_cut_run(&fixture.host, fixture.chat_id).is_err());
        assert_eq!(on_disk(&fixture.chats_path, "halted"), 1);
        assert_eq!(
            on_disk(&fixture.chats_path, "unfinished WHERE state = 'settled'"),
            1
        );

        // When the run is already dispatched and no provider handle is hosted,
        // the ownership pre-check fails before mutating unfinished or halted.
        let fixture = cut_off_run_fixture(true);
        assert_eq!(
            on_disk(&fixture.chats_path, "unfinished WHERE state = 'cut_off'"),
            1
        );
        assert_eq!(on_disk(&fixture.chats_path, "halted"), 0);
        let error = stop_cut_run(&fixture.host, fixture.chat_id).unwrap_err();
        assert_eq!(
            error,
            "The exact provider ownership is unavailable for cancellation"
        );
        assert_eq!(on_disk(&fixture.chats_path, "halted"), 0);
        assert_eq!(
            on_disk(&fixture.chats_path, "unfinished WHERE state = 'cut_off'"),
            1
        );
    }

    /// A reopened session sharing the same provider conversation stops the
    /// earlier cut-off run rather than reporting that nothing waits.
    #[test]
    fn stop_cut_run_matches_reopened_session_by_conversation() {
        use crate::host::unfinished::tests::on_disk;

        let fixture = cut_off_run_fixture(false);
        let (other, other_handle, _, _) = start_live_chat(
            &fixture.host,
            fixture._directory.path(),
            "other-conversation",
            false,
        );
        assert_eq!(stop_cut_run(&fixture.host, other.id), Ok(false));

        let (reopened, reopened_handle, _, _) = start_live_chat(
            &fixture.host,
            fixture._directory.path(),
            "conversation",
            false,
        );
        assert_ne!(reopened.id, fixture.chat_id);
        assert_eq!(stop_cut_run(&fixture.host, reopened.id), Ok(true));

        let registry = super::registry(&fixture.host).unwrap();
        let ended = registry.lock().unwrap().agent_run(fixture.run_id).unwrap();
        assert_eq!(ended.state, State::Cancelled);
        assert_eq!(
            on_disk(&fixture.chats_path, "unfinished WHERE state = 'settled'"),
            1
        );
        other_handle.close().unwrap();
        reopened_handle.close().unwrap();
    }

    /// Stopping a cut-off run after the courier has already started it in a
    /// live chat interrupts the provider instead of refusing.
    #[test]
    fn stop_cut_run_stops_already_started_cut_run_without_refusal() {
        use crate::host::unfinished::tests::on_disk;

        for busy in [true, false] {
            let fixture = cut_off_run_fixture(false);
            let (reopened, handle, _instance, interrupted) = start_live_chat(
                &fixture.host,
                fixture._directory.path(),
                "conversation",
                busy,
            );
            #[cfg(target_os = "linux")]
            let reopened_id = reopened.id;
            {
                let registry = super::registry(&fixture.host).unwrap();
                let mut registry = registry.lock().unwrap();
                let previous = registry.agent(fixture.agent_id).unwrap().session.unwrap();
                registry
                    .bind_agent(
                        fixture.agent_id,
                        Some(&previous),
                        HostedSession::Chat(reopened),
                    )
                    .unwrap();
                let current = Accepted {
                    agent: registry.agent(fixture.agent_id).unwrap(),
                    run: registry.agent_run(fixture.run_id).unwrap(),
                    created: true,
                };
                assert!(registry.claim_agent_dispatch(&current, 4).unwrap());
                registry
                    .update_agent_run(
                        fixture.run_id,
                        current.run.revision,
                        Update::Started {
                            provider_key: "continued-turn".into(),
                        },
                        5,
                    )
                    .unwrap();
                let cuts = registry.cut_off_runs_going_on().unwrap();
                assert!(
                    cuts.iter()
                        .any(|cut| cut.run == fixture.run_id && !cut.waits),
                    "expected started cut-off run with waits=false: {cuts:?}"
                );
            }
            #[cfg(target_os = "linux")]
            {
                let mut state = fixture.host.lock().unwrap();
                state
                    .workspace_deferred_interaction
                    .insert(reopened_id, _instance);
                assert!(deferred_interactive_record(&state, reopened_id).is_some());
            }

            assert_eq!(
                stop_cut_run(&fixture.host, fixture.chat_id),
                Ok(true),
                "busy={busy}"
            );
            assert_eq!(
                interrupted.load(std::sync::atomic::Ordering::SeqCst),
                busy,
                "busy={busy}"
            );
            assert_eq!(
                on_disk(&fixture.chats_path, "unfinished WHERE state = 'settled'"),
                1
            );
            handle.close().unwrap();
        }
    }

    /// Stopping a cut-off run through `waits::plan` succeeds before the mailbox
    /// courier is installed, while non-cut-off stops report unavailable or ask
    /// again while startup is still taking sessions up.
    #[test]
    fn plan_stop_cut_run_succeeds_without_mailbox() {
        use crate::terminal_ipc::{
            DAEMON_TAKING_OVER,
            named::{LimitWaitChange, LimitWaits, LimitWaitsReply},
        };

        let fixture = cut_off_run_fixture(false);
        assert!(fixture.host.services().mailbox().is_none());

        let reply = super::continuation::plan(
            &fixture.host,
            &LimitWaits {
                chats: vec![fixture.chat_id],
                change: Some(LimitWaitChange::Stop),
            },
        )
        .unwrap();
        assert_eq!(reply, LimitWaitsReply::default());
        let registry = super::registry(&fixture.host).unwrap();
        assert_eq!(
            registry
                .lock()
                .unwrap()
                .agent_run(fixture.run_id)
                .unwrap()
                .state,
            State::Cancelled
        );

        let unknown = LimitWaits {
            chats: vec![TerminalId::new()],
            change: Some(LimitWaitChange::Stop),
        };
        let open_error = super::continuation::plan(&fixture.host, &unknown).unwrap_err();
        assert_eq!(open_error.code, ProtocolErrorCode::InvalidRequest);
        assert_eq!(
            open_error.message,
            "The daemon is not ready to carry conversations on"
        );

        fixture.host.lifecycle().taking_up().begin();
        let starting_error = super::continuation::plan(&fixture.host, &unknown).unwrap_err();
        assert_eq!(starting_error.code, ProtocolErrorCode::TerminalUnavailable);
        assert_eq!(starting_error.message, DAEMON_TAKING_OVER);
        assert!(starting_error.retryable);
    }

    /// When a courier has already claimed a cut-off `Accepted` run and the
    /// person stops it before `agent-dispatch` takes the agent gate, `stop_run`
    /// marks the continuation forgone so dispatch cancels instead of sending.
    #[test]
    fn stop_cut_run_forgoes_claimed_accepted_continuation_before_dispatch() {
        use crate::host::unfinished::tests::on_disk;

        let fixture = cut_off_run_fixture(false);
        let (reopened, handle, _, interrupted) = start_live_chat(
            &fixture.host,
            fixture._directory.path(),
            "conversation",
            false,
        );
        let current = {
            let registry = super::registry(&fixture.host).unwrap();
            let mut registry = registry.lock().unwrap();
            let previous = registry.agent(fixture.agent_id).unwrap().session.unwrap();
            registry
                .bind_agent(
                    fixture.agent_id,
                    Some(&previous),
                    HostedSession::Chat(reopened),
                )
                .unwrap();
            let accepted = Accepted {
                agent: registry.agent(fixture.agent_id).unwrap(),
                run: registry.agent_run(fixture.run_id).unwrap(),
                created: true,
            };
            assert!(registry.claim_agent_dispatch(&accepted, 4).unwrap());
            Accepted {
                agent: registry.agent(fixture.agent_id).unwrap(),
                run: registry.agent_run(fixture.run_id).unwrap(),
                created: true,
            }
        };

        assert_eq!(stop_cut_run(&fixture.host, fixture.chat_id), Ok(true));
        assert!(!interrupted.load(std::sync::atomic::Ordering::SeqCst));
        let registry = super::registry(&fixture.host).unwrap();
        assert_eq!(
            registry
                .lock()
                .unwrap()
                .agent_run_continuation_forgone(fixture.run_id),
            Ok(true)
        );
        assert_eq!(
            super::continues_after_update(&registry, &current),
            Err((State::Cancelled, "its owner interrupted it".into()))
        );
        assert_eq!(on_disk(&fixture.chats_path, "halted"), 2);
        assert_eq!(
            on_disk(&fixture.chats_path, "unfinished WHERE state = 'settled'"),
            1
        );
        handle.close().unwrap();
    }

    /// A read-only history viewer sharing the agent's session descriptor is
    /// never mistaken for a live or completed provider handle.
    #[test]
    fn stop_cut_run_ignores_read_only_history_handle_at_source_id() {
        use crate::host::unfinished::tests::on_disk;

        let fixture = cut_off_run_fixture(true);
        let source = {
            let registry = super::registry(&fixture.host).unwrap();
            let registry = registry.lock().unwrap();
            let Some(HostedSession::Chat(source)) =
                registry.agent(fixture.agent_id).unwrap().session
            else {
                panic!("expected chat session");
            };
            source
        };
        let mut recipe = source.launch.recipe.clone();
        recipe.program = "/bin/cat".into();
        recipe.arguments.clear();
        let mut spec = chat::protocol::ProcessSpec::from(&recipe);
        spec.transport = chat::protocol::TransportSpec::History;
        let mut adapter = LiveCutAdapter {
            busy: false,
            interrupted: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        };
        let mut initial = chat::protocol::Adapter::initialize(&mut adapter).unwrap();
        let store = chat::runtime::preflight(&spec, &mut initial).unwrap();
        let handle = chat::runtime::Handle::start(
            spec,
            Box::new(adapter),
            initial,
            store,
            source.launch.session_id.clone(),
            |_| {},
        )
        .unwrap();
        assert!(handle.is_read_only_history());

        let stream = crate::host::chat::presentation::ChatStream::shared(
            handle.clone(),
            uuid::Uuid::new_v4(),
            &source,
            [(EXECUTION_CLIENT, false)].into(),
            Default::default(),
        );
        fixture.host.lock().unwrap().chats.insert(
            source.id,
            crate::host::chat::Record {
                console_recipe: None,
                paired_terminal: None,
                source_process: None,
                completion_observed: false,
                stream,
            },
        );

        let error = stop_cut_run(&fixture.host, fixture.chat_id).unwrap_err();
        assert_eq!(
            error,
            "The exact provider ownership is unavailable for cancellation"
        );
        assert_eq!(on_disk(&fixture.chats_path, "halted"), 0);
        assert_eq!(
            on_disk(&fixture.chats_path, "unfinished WHERE state = 'cut_off'"),
            1
        );
        handle.close().unwrap();
    }
}
