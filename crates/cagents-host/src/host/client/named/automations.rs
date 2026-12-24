//! Automations and the panes their runs open.

use super::*;

pub(super) fn for_chat(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let request = payload::<ChatAutomations>(frame)?;
    let gate = control_gate(host);
    let _shared = gate.shared();
    // Admitted as the baseline automation listing is.
    admit_shared_request(
        host,
        client_id,
        &ClientRequest::Automation {
            authority: request.authority.clone(),
            operation: crate::automations::Request::List {
                after: None,
                limit: 1,
            },
        },
    )?;
    let related = crate::host::chat_activity::automations(host, &request.authority, request.chat)?;
    reply::<ChatAutomations>(frame, proof, related, Vec::new())
}

pub(super) fn with_visibility(
    host: &SharedHost,
    client_id: ClientId,
    stream: &UnixStream,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let AutomationWithVisibility {
        authority,
        mut operation,
        visibility,
    } = frame.decode_payload().map_err(|_| {
        ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "invalid automation visibility request payload",
            false,
        )
    })?;
    if !AutomationWithVisibility::applies_to(&operation) {
        return Err(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "this automation operation does not carry visibility",
            false,
        ));
    }
    if let Some(definition) = operation.definition_mut() {
        definition.visibility = visibility;
    }
    refuse_event_automation_to_older_peer(host, &operation)?;
    crate::host::automations::service::keep_what_older_peers_lack(host, &mut operation);
    let (response, extras) = automation_response(host, client_id, stream, authority, operation)?;
    if carries_event_definition(&response) {
        return Err(needs_newer_peer());
    }
    reply::<AutomationWithVisibility>(
        frame,
        proof,
        AutomationWithVisibilityReply(response),
        extras,
    )
}

pub(super) fn json(
    host: &SharedHost,
    client_id: ClientId,
    stream: &UnixStream,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let AutomationJson {
        authority,
        operation,
    } = frame.decode_payload().map_err(|_| {
        ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "invalid automation request payload",
            false,
        )
    })?;
    let (response, extras) = automation_response(host, client_id, stream, authority, operation)?;
    reply::<AutomationJson>(
        frame,
        proof,
        AutomationWithVisibilityReply(response),
        extras,
    )
}

pub(super) fn run_detail(
    host: &SharedHost,
    client_id: ClientId,
    stream: &UnixStream,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let AutomationRunDetail { authority, lookup } = payload(frame)?;
    let operation = match lookup {
        AutomationRunLookup::Firing(id) => crate::automations::Request::ShowFiring { id },
        AutomationRunLookup::Run(run) => crate::automations::Request::ShowRun { run },
    };
    let (response, extras) = automation_response(host, client_id, stream, authority, operation)?;
    let crate::automations::Response::Detail(detail) = response else {
        return Err(ProtocolError::new(
            ProtocolErrorCode::Internal,
            "automation run detail request returned an unexpected reply",
            false,
        ));
    };
    reply::<AutomationRunDetail>(frame, proof, AutomationRunDetailReply(detail), extras)
}

pub(super) fn open_pane(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let AutomationOpenPane {
        authority,
        agent,
        source,
    } = payload(frame)?;
    if authority.token().is_some() {
        return Err(ProtocolError::new(
            ProtocolErrorCode::PermissionDenied,
            "An agent cannot open an automation pane on the user's behalf",
            false,
        ));
    }
    let gate = control_gate(host);
    let _shared = gate.shared();
    admit_shared_request(
        host,
        client_id,
        &ClientRequest::EditWorkspaceModel {
            edit: crate::workspace_model::ModelEdit::AgentsChanged,
        },
    )?;
    let registry = crate::host::agent_execution::registry(host)
        .map_err(crate::host::automations::service::Error::from)
        .map_err(crate::host::automations::service::Error::into_protocol)?;
    // Fresh-run settlement holds this gate while deciding whether
    // to keep the pane and proving provider teardown.
    let agent_gate = crate::host::agent_execution::agent_gate(host, agent);
    let _agent = agent_gate.lock().unwrap_or_else(|p| p.into_inner());
    let pane = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .open_automation_pane(agent, &source)
        .map_err(crate::host::automations::service::Error::from)
        .map_err(crate::host::automations::service::Error::into_protocol)?;
    crate::host::agent_execution::announce(host, &registry);
    reply::<AutomationOpenPane>(
        frame,
        proof,
        crate::terminal_ipc::named::OpenedPane(pane),
        Vec::new(),
    )
}
