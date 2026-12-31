//! Requests that release admission for their slow parts, or take it only for
//! the parts that need it.

use super::*;
use crate::account::routing::Hold;

/// An older window may still ask for a merged worktree to be removed by
/// itself. It is admitted like any request, and the worktree stays.
pub(super) fn keep_merged_worktree(
    host: &SharedHost,
    client_id: ClientId,
    gate: &ControlGate,
    request: &ClientRequest,
) -> Result<RequestOutcome<Answer>, WireFailure> {
    let _shared = gate.shared();
    ensure_control_open(host)?;
    crate::host::agent_execution::terminals::admit(host, client_id, request)?;
    Ok((
        ServerResponse::DeviceOperation {
            reply: crate::device_service::Reply::MergedWorktreeRemoved(None),
        }
        .into(),
        Vec::new(),
        false,
    ))
}

/// The proof reads this daemon through its own socket, as a window on this
/// computer does, so it must not hold admission while it does: an ordinary
/// request taken inside another's admission can deadlock behind a queued
/// exclusive one. It is admitted like any request, then runs on this
/// connection's thread with nothing held, and each read it makes is
/// admitted on its own.
pub(super) fn prove_terminal_close(
    host: &SharedHost,
    client_id: ClientId,
    gate: &ControlGate,
    request: &ClientRequest,
    proof: &crate::close_proof::CloseProofRequest,
    stream: Option<&UnixStream>,
) -> Result<RequestOutcome<Answer>, WireFailure> {
    {
        let _shared = gate.shared();
        ensure_request_open(host, request)?;
        ensure_startup_recovery_request(host, request)?;
        crate::host::agent_execution::terminals::admit(host, client_id, request)?;
    }
    if stream.is_some_and(|stream| request_abandoned(stream, true)) {
        return Err(WireFailure::Abandoned);
    }
    let reply = close_terminal_proof(host, proof.clone())?;
    if stream.is_some_and(|stream| request_abandoned(stream, true)) {
        return Err(WireFailure::Abandoned);
    }
    Ok((
        ServerResponse::DeviceOperation { reply }.into(),
        Vec::new(),
        false,
    ))
}

/// Moving an idle conversation to another account copies its history,
/// closes it and waits for the provider to open it there, which takes
/// seconds. The switch fences that conversation and leaves the gate for the
/// slow parts, so nothing else waits for it. Its client can take it back
/// until the original closes.
pub(super) fn switch_account(
    host: &SharedHost,
    client_id: ClientId,
    gate: &Arc<ControlGate>,
    request: &ClientRequest,
    source: &crate::chat::Session,
    replacement: &crate::chat::Session,
    generation: u64,
    execution_environment: &crate::terminal_ipc::ChatExecutionEnvironment,
    stream: Option<&UnixStream>,
) -> Result<RequestOutcome<Answer>, WireFailure> {
    // Compiled only into debug builds, and inert outside a native-evidence
    // fixture that asks for it.
    #[cfg(debug_assertions)]
    crate::host::fixture_hold::hold_from_switch(gate);
    let until = Instant::now() + ACCOUNT_SWITCH_PATIENCE;
    let withdrawn = || stream.is_some_and(|stream| request_abandoned(stream, true));
    let admit = || -> Result<_, WireFailure> {
        let shared = gate.shared_until_while_connected(until, withdrawn)?;
        admission(request, || admit_shared_request(host, client_id, request))?;
        Ok(shared)
    };
    // A move the daemon began by itself yields to this one, and needs the
    // gate to do so.
    drop(admit()?);
    crate::host::agent_execution::continuation::yields_to_switch(host, source.id, until, withdrawn)
        .map_err(|failure| {
            if withdrawn() {
                WireFailure::Abandoned
            } else {
                failure.into()
            }
        })?;
    let shared = admit()?;
    // A window records so where the person picked the account, and only then:
    // a conversation that is to stay where it is never moves by itself.
    let chosen = Hold::recorded(&replacement.launch.recipe) == Some(Hold::Pinned);
    let response = crate::host::chat::recover_account(
        host,
        client_id,
        source.clone(),
        replacement.clone(),
        Some(crate::host::chat::AutomaticSwitch {
            generation,
            shared: Some(shared),
            until,
            withdrawn: &withdrawn,
            chosen,
            keeps_settings: true,
            carried_queue: None,
        }),
        execution_environment.clone(),
    )
    .map_err(|failure| {
        if failure.code == ProtocolErrorCode::NotAdmitted && withdrawn() {
            WireFailure::Abandoned
        } else {
            failure.into()
        }
    })?;
    let extras = dispatch::chat_attachment_extras(host, &response);
    Ok((response.into(), extras, false))
}

/// Install only the physical token under a short writer. Provider and
/// registry work runs outside global admission while related starts refuse.
pub(super) fn change_account(
    host: &SharedHost,
    client_id: ClientId,
    gate: &ControlGate,
    request: &ClientRequest,
    operation: &crate::account::remote::Operation,
) -> Result<RequestOutcome<Answer>, WireFailure> {
    use crate::account::remote::Operation;
    {
        let _shared = gate.shared();
        ensure_control_open(host)?;
        ensure_startup_recovery_request(host, request)?;
        crate::host::agent_execution::terminals::admit(host, client_id, request)?;
    }
    let value = if let Operation::RemovalPlan { id } = operation {
        crate::account::remote::removal_plan(id)
    } else {
        let reservation = match operation {
            Operation::Restore { .. } => {
                crate::host::account_lifecycle::reserve_restore(host, operation)?
            }
            _ => crate::host::account_lifecycle::Reservation::for_operation(host, operation)?,
        };
        crate::account::remote::execute_reserved(operation.clone(), &reservation)
    }
    .map_err(lifecycle_refusal)?;
    Ok((
        ServerResponse::DeviceOperation {
            reply: crate::device_service::Reply::AccountLifecycle(value),
        }
        .into(),
        Vec::new(),
        false,
    ))
}

/// Asks the shell for its search path before the accounts are read under
/// ordinary admission.
pub(super) fn ask_shell(
    host: &SharedHost,
    client_id: ClientId,
    gate: &ControlGate,
    request: &ClientRequest,
    operation: &crate::device_service::Operation,
) -> Result<(), WireFailure> {
    let refresh = matches!(operation, crate::device_service::Operation::AccountsRefresh);
    if refresh || !crate::account::probe::shell_asked() {
        {
            let _shared = gate.shared();
            ensure_request_open(host, request)?;
            ensure_startup_recovery_request(host, request)?;
            crate::host::agent_execution::terminals::admit(host, client_id, request)?;
        }
        // Shell startup can take seconds. The normal admission below
        // checks again before reading and sweeping the on-disk registry.
        read_shell(refresh)?;
    }
    Ok(())
}

/// Asks the shell for its search path, again with `refresh`. That can take
/// seconds, so nothing holds admission meanwhile.
fn read_shell(refresh: bool) -> Result<(), ProtocolError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| {
            ProtocolError::new(ProtocolErrorCode::Internal, error.to_string(), false)
        })?;
    runtime.block_on(async {
        if refresh {
            crate::account::probe::refresh_search_path().await;
        } else {
            crate::account::probe::search_path().await;
        }
    });
    Ok(())
}

pub(super) fn start_agent<'gate>(
    host: &SharedHost,
    client_id: ClientId,
    gate: &'gate ControlGate,
    shared: &mut Option<Shared<'gate>>,
    request: &ClientRequest,
    authority: &crate::agent_execution::Authority,
    submit: &crate::agent_execution::Submit,
    spec: &crate::agent_execution::Spec,
    stream: Option<&UnixStream>,
) -> Result<RequestOutcome<Answer>, WireFailure> {
    let started = spawn_agent(
        host,
        client_id,
        gate,
        shared,
        request,
        authority,
        submit,
        &[],
        spec,
        crate::host::agent_execution::Unnamed::Provider,
        stream,
    )?;
    Ok((
        ServerResponse::Agent(crate::agent_execution::Reply::Accepted(started.accepted)).into(),
        Vec::new(),
        false,
    ))
}

/// Refuses a new agent of `provider` where its CLI isn't installed, before
/// there is an agent, or a channel for one, that could only fail. The launch
/// reads the shell's startup afresh, so one that looks missing is looked for
/// there first: it may have been installed since the daemon last asked.
fn require_cli<'gate>(
    host: &SharedHost,
    client_id: ClientId,
    gate: &'gate ControlGate,
    shared: &mut Option<Shared<'gate>>,
    request: &ClientRequest,
    authority: &crate::agent_execution::Authority,
    submit: &crate::agent_execution::Submit,
    provider: crate::agent::Provider,
    stream: Option<&UnixStream>,
) -> Result<(), WireFailure> {
    use crate::account::{install, probe};
    if probe::finds_cli(provider)
        || crate::host::agent_execution::already_spawned(host, authority, submit)?
    {
        return Ok(());
    }
    drop(shared.take());
    read_shell(true)?;
    *shared = Some(gate.shared());
    if stream.is_some_and(|stream| request_abandoned(stream, false)) {
        return Err(WireFailure::Abandoned);
    }
    admit_shared_request(host, client_id, request)?;
    if probe::finds_cli(provider) {
        return Ok(());
    }
    Err(ProtocolError::new(
        ProtocolErrorCode::InvalidRequest,
        install::refusal(provider),
        false,
    )
    .into())
}

/// Starts the agent `submit` asks for, admitted as `request`. Account probes
/// hold their own account-home lock and launch admission. Let shutdown and
/// updates take the control gate while a provider answers, then admit the
/// original request again.
pub(super) fn spawn_agent<'gate>(
    host: &SharedHost,
    client_id: ClientId,
    gate: &'gate ControlGate,
    shared: &mut Option<Shared<'gate>>,
    request: &ClientRequest,
    authority: &crate::agent_execution::Authority,
    submit: &crate::agent_execution::Submit,
    attachments: &[crate::chat::Attachment],
    spec: &crate::agent_execution::Spec,
    unnamed: crate::host::agent_execution::Unnamed,
    stream: Option<&UnixStream>,
) -> Result<crate::host::agent_execution::Started, WireFailure> {
    require_cli(
        host,
        client_id,
        gate,
        shared,
        request,
        authority,
        submit,
        spec.provider,
        stream,
    )?;
    let started = crate::host::agent_execution::spawn(
        host,
        authority,
        submit,
        attachments,
        spec,
        unnamed,
        |refresh| {
            drop(shared.take());
            refresh.run(host)?;
            *shared = Some(gate.shared());
            if stream.is_some_and(|stream| request_abandoned(stream, false)) {
                return Err(WireFailure::Abandoned);
            }
            admit_shared_request(host, client_id, request)?;
            Ok(())
        },
    )?;
    crate::host::agent_execution::handed_over(host, authority, submit, &started.accepted);
    Ok(started)
}

/// A reply to mail a linked device relayed here goes back to that device,
/// which may take a while to reach. Like a slow forge, it must not hold
/// back shutdown, updates or other requests meanwhile.
pub(super) fn reply_to_device(
    host: &SharedHost,
    gate: &ControlGate,
    shared: Option<Shared<'_>>,
    operation: &crate::agent_execution::Operation,
    reply: crate::host::agent_execution::mailbox::DeviceReply,
    stream: Option<&UnixStream>,
) -> Result<RequestOutcome<Answer>, WireFailure> {
    use crate::agent_execution::{Operation, Reply, mailbox::Handed};

    let delivery = carry_to_device(host, gate, shared, reply, stream)?;
    let reply = match operation {
        Operation::SendMessage(_) => Reply::Sent(delivery.sent),
        Operation::Send(_) => Reply::Delivered(delivery),
        _ => Reply::Handed(Handed {
            delivery,
            agent: None,
        }),
    };
    Ok((ServerResponse::Agent(reply).into(), Vec::new(), false))
}

/// Takes `reply` to its device outside the admission `shared` holds, and says
/// how it reaches its recipient there.
pub(super) fn carry_to_device(
    host: &SharedHost,
    gate: &ControlGate,
    shared: Option<Shared<'_>>,
    reply: crate::host::agent_execution::mailbox::DeviceReply,
    stream: Option<&UnixStream>,
) -> Result<crate::agent_execution::mailbox::Delivery, WireFailure> {
    drop(shared);
    if stream.is_some_and(|stream| request_abandoned(stream, false)) {
        return Err(WireFailure::Abandoned);
    }
    let sent = reply.send().map_err(agent_acceptance_refusal)?;
    if sent.needs_record() {
        let _shared = gate.shared();
        if ensure_control_open(host).is_ok() {
            return Ok(sent.record().map_err(agent_acceptance_refusal)?);
        }
    }
    Ok(sent.into_delivery())
}

/// How long after an agent's close was asked for it still waits for the move
/// that closes the agent. Its caller waits 75 seconds in all, of which the
/// close that follows can take 40.
const AGENT_MOVE_PATIENCE: Duration = Duration::from_secs(30);

/// Closes an agent. One whose conversation is changing accounts by itself is
/// closed where it arrives, for which the move enters the gate itself. The
/// owner asked once, so this waits for that outside the gate, then admits the
/// original request again.
pub(super) fn close_agent<'gate>(
    host: &SharedHost,
    client_id: ClientId,
    gate: &'gate ControlGate,
    shared: &mut Option<Shared<'gate>>,
    request: &ClientRequest,
    authority: &crate::agent_execution::Authority,
    operation: &crate::agent_execution::Operation,
    agent: crate::model::AgentId,
    stream: Option<&UnixStream>,
) -> Result<RequestOutcome<Answer>, WireFailure> {
    use crate::host::agent_execution::{continuation, process_request};

    let asked = Instant::now();
    let close = || process_request(host, authority.clone(), operation.clone());
    let mut closed = close();
    let moving = if closed.is_err() {
        continuation::closes_on_arrival(host, authority, agent)
    } else {
        None
    };
    if let Some(moving) = moving {
        drop(shared.take());
        let arrived = moving.settled_within(AGENT_MOVE_PATIENCE.saturating_sub(asked.elapsed()));
        *shared = Some(gate.shared());
        if stream.is_some_and(|stream| request_abandoned(stream, false)) {
            return Err(WireFailure::Abandoned);
        }
        admit_shared_request(host, client_id, request)?;
        closed = match arrived {
            Ok(_) => close(),
            Err(still_moving) => Err(still_moving.into()),
        };
    }
    let reply = closed.map_err(agent_acceptance_refusal)?;
    Ok((ServerResponse::Agent(reply).into(), Vec::new(), false))
}

pub(super) fn run_command(
    host: &SharedHost,
    client_id: ClientId,
    gate: &ControlGate,
    shared: Option<Shared<'_>>,
    request: &ClientRequest,
    authority: &crate::agent_execution::Authority,
    run: &crate::commands::RunRequest,
    stream: Option<&UnixStream>,
) -> Result<RequestOutcome<Answer>, WireFailure> {
    use crate::commands::Response;
    use crate::host::commands::Preparation;

    // A run may read Git remotes and ask GitHub. Keep those reads outside
    // control admission so a slow forge cannot hold back other surfaces.
    drop(shared);
    let response = match crate::host::commands::prepare(host, authority, run) {
        Ok(Preparation::Done(response)) => response,
        Err(error) => Response::Refused(error),
        Ok(Preparation::Start(prepared)) => {
            if stream.is_some_and(|stream| request_abandoned(stream, false)) {
                return Err(WireFailure::Abandoned);
            }
            let _shared = gate.shared();
            ensure_request_open(host, request)?;
            ensure_startup_recovery_request(host, request)?;
            crate::host::agent_execution::terminals::admit(host, client_id, request)?;
            crate::host::commands::accept(host, authority, run, *prepared)
                .unwrap_or_else(Response::Refused)
        }
    };
    Ok((ServerResponse::Command(response).into(), Vec::new(), false))
}
