//! Starting a chat, or resuming a stopped one.

use super::*;

pub(super) fn prepare_pane_resume(
    host: &SharedHost,
    client: ClientId,
    origin: Box<crate::terminal_ipc::PaneResumeOrigin>,
    source: crate::chat::Session,
    with_queue: bool,
) -> Result<ServerResponse, ProtocolError> {
    if with_queue {
        return prepare_resume_with_queue(host, client, source, Some(&origin));
    }
    let session = prepare_client_resume(host, client, source, Some(&origin))?;
    Ok(ServerResponse::ChatResumePrepared { session })
}

pub(super) fn resume(
    host: &SharedHost,
    client: ClientId,
    source: crate::chat::Session,
    execution_environment: crate::terminal_ipc::ChatExecutionEnvironment,
) -> Result<ServerResponse, ProtocolError> {
    // A window and the next managed prompt can target the same
    // parked Codex actor. The managed path already takes this gate.
    let start = if source.launch.provider == Provider::Codex
        && client != crate::host::agent_execution::EXECUTION_CLIENT
    {
        codex_reconnect::binding(host, source.id)?
            .map(|(_, agent)| crate::host::agent_execution::start_gate(host, agent.id))
    } else {
        None
    };
    let _start = start
        .as_ref()
        .map(|gate| gate.lock().unwrap_or_else(|p| p.into_inner()));
    resume_direct(
        host,
        client,
        source,
        execution_environment,
        (client != crate::host::agent_execution::EXECUTION_CLIENT).then_some(&Origin::User),
        None,
    )
}

pub(super) fn start_selected(
    host: &SharedHost,
    client: ClientId,
    session: crate::chat::Session,
    source: HostSessionProof,
    token: String,
) -> Result<ServerResponse, ProtocolError> {
    validate_proof(Some(&source), host.proof())?;
    // Consume the preview only for its own token: a mismatched
    // request must leave the pending selection intact for the client
    // that owns it.
    let selection = host
        .chat_bindings()
        .take_matching(session.id, &token)
        .ok_or_else(|| {
            error("This selection has no matching preview; preview the conversation again")
        })?;
    start(
        host,
        client,
        client_session(host, session),
        Some(source),
        false,
        Some(selection),
        Default::default(),
    )
}

pub(super) fn start_chat(
    host: &SharedHost,
    client: ClientId,
    session: crate::chat::Session,
    source: Option<HostSessionProof>,
    terminate_source: bool,
    execution_environment: crate::terminal_ipc::ChatExecutionEnvironment,
) -> Result<ServerResponse, ProtocolError> {
    let session = normalize_start_session(host, session)?;
    if source.is_none()
        && !terminate_source
        && let Some(resumed) = codex_reconnect::resume_finished_run(host, client, &session)?
    {
        return attachment::attach(host, client, resumed);
    }
    let id = session.id;
    let plain_resume = source.is_none();
    let response = start(
        host,
        client,
        session,
        source,
        terminate_source,
        None,
        execution_environment,
    )?;
    // A resumed conversation keeps the agent its stopped predecessor
    // bound: its row, pane and channel move to the running successor.
    // The provider already runs, so a refusal leaves the agent with
    // the ended process (still closable) rather than failing the start.
    let followed = host.chat_presentation().session(id).is_some_and(|started| {
        if crate::host::agent_execution::follow_restart(host, &started) {
            if client != crate::host::agent_execution::EXECUTION_CLIENT {
                crate::host::agent_execution::send_refused_prompt_once_signed_in(host, started);
            }
            true
        } else {
            false
        }
    });
    if !followed
        && plain_resume
        && let ServerResponse::ChatAttached {
            session: attached, ..
        } = &response
    {
        adopt_resumed_plain_chat_pane(host, attached);
    }
    announce_exited_queues_after_start(host, client, &response);
    Ok(response)
}
