//! Automations and the panes their runs open.
//!
//! These replies are JSON text, so an older client reads a field added since
//! as one it can ignore. A new value of a field isn't: [`as_known_to`] leaves
//! those out for it.

use super::*;
use crate::{
    automations::{Response, When},
    terminal_ipc::{STEWARD_QUEUE, encoding_for},
};

/// What a client of `protocol` can read of `response`: a list without what it
/// doesn't know starts an automation, and nothing about such an automation
/// alone.
fn as_known_to(protocol: u16, mut response: Response) -> Result<Response, ProtocolError> {
    let unknown = |when: &When| !known_to(protocol, when);
    let alone = match &mut response {
        Response::Listed(automations) => {
            for automation in automations {
                automation.event.take_if(|when| !known_to(protocol, when));
            }
            false
        }
        Response::Automation(automation) => unknown(&automation.definition.when),
        Response::Proposal(proposal) => {
            unknown(&proposal.definition.when) || unknown(&proposal.requested.when)
        }
        Response::Detail(detail) => unknown(&detail.definition.when),
        _ => false,
    };
    if alone {
        return Err(needs_newer_peer());
    }
    Ok(response)
}

fn known_to(protocol: u16, when: &When) -> bool {
    protocol >= STEWARD_QUEUE || !matches!(when, When::StewardQueue { .. })
}

/// Replies as the client's protocol names what started a run.
fn automation_reply<R: Operation>(
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
    payload: R::Reply,
    extras: Vec<ServerMessage>,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    encoding_for(frame.version, || reply::<R>(frame, proof, payload, extras))
}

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
    refuse_unknown_automation(host, &operation, |when| !when.is_event())?;
    crate::host::automations::service::keep_what_older_peers_lack(host, &mut operation);
    let (response, extras) = automation_response(host, client_id, stream, authority, operation)?;
    if carries_event_definition(&response) {
        return Err(needs_newer_peer());
    }
    automation_reply::<AutomationWithVisibility>(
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
    refuse_unknown_automation(host, &operation, |when| known_to(frame.version, when))?;
    let (response, extras) = automation_response(host, client_id, stream, authority, operation)?;
    let response = as_known_to(frame.version, response)?;
    automation_reply::<AutomationJson>(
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
    let Response::Detail(detail) = as_known_to(frame.version, response)? else {
        return Err(ProtocolError::new(
            ProtocolErrorCode::Internal,
            "automation run detail request returned an unexpected reply",
            false,
        ));
    };
    automation_reply::<AutomationRunDetail>(frame, proof, AutomationRunDetailReply(detail), extras)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::automations::{PromptScope, Summary, Visibility};

    #[test]
    fn a_list_leaves_out_an_event_its_reader_does_not_know() {
        let summary = |event| Summary {
            id: uuid::Uuid::nil(),
            revision: 1,
            name: "Steward".into(),
            provider: crate::agent::Provider::Claude,
            directory: "/work".into(),
            enabled: true,
            next: None,
            active_firing: None,
            last_state: None,
            waiting: None,
            blocked: None,
            paused_because: None,
            visibility: Visibility::Headless,
            event: Some(event),
            builtin: None,
            command: None,
        };
        let queue = When::StewardQueue {
            scope: PromptScope::Everywhere,
            at_once: 1,
        };
        let merged = When::PullRequestMerged {
            scope: PromptScope::Everywhere,
        };
        let listed = Response::Listed(vec![summary(queue.clone()), summary(merged.clone())]);
        let events = |protocol| {
            let Ok(Response::Listed(listed)) = as_known_to(protocol, listed.clone()) else {
                panic!("a list is always answered");
            };
            listed
                .into_iter()
                .map(|automation| automation.event)
                .collect::<Vec<_>>()
        };
        assert_eq!(events(STEWARD_QUEUE - 1), [None, Some(merged.clone())]);
        assert_eq!(events(STEWARD_QUEUE), [Some(queue), Some(merged)]);
    }
}
