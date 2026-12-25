//! Requests agents make, and the automations and commands they manage.

use super::*;

pub(super) fn authenticate(
    host: &SharedHost,
    client_id: ClientId,
    authority: crate::agent_execution::Authority,
) -> Result<RequestOutcome, ProtocolError> {
    crate::host::agent_execution::terminals::authenticate(host, client_id, &authority)?;
    Ok((ServerResponse::Accepted, Vec::new(), false))
}

pub(super) fn automation(
    host: &SharedHost,
    authority: crate::agent_execution::Authority,
    operation: crate::automations::Request,
) -> Result<RequestOutcome, ProtocolError> {
    let reply =
        crate::host::automations::service::process_under_control(host, authority, operation)
            .map_err(crate::host::automations::service::Error::into_protocol)?;
    Ok((ServerResponse::Automation(reply), Vec::new(), false))
}

pub(super) fn command(
    host: &SharedHost,
    client_id: ClientId,
    authority: crate::agent_execution::Authority,
    operation: crate::commands::Request,
) -> Result<RequestOutcome, ProtocolError> {
    let names_followers = host.client_standing().names_followers(client_id);
    let response = crate::host::commands::manage(host, &authority, operation, names_followers)
        .unwrap_or_else(crate::commands::Response::Refused);
    Ok((ServerResponse::Command(response), Vec::new(), false))
}

pub(super) fn process(
    host: &SharedHost,
    client_id: ClientId,
    authority: crate::agent_execution::Authority,
    operation: crate::agent_execution::Operation,
) -> Result<RequestOutcome, ProtocolError> {
    if matches!(
        &operation,
        crate::agent_execution::Operation::Context {
            scope: crate::agent_execution::directory::Scope::All,
            standing: false,
        }
    ) {
        host.watchers()
            .mobile_snapshot_started(client_id, crate::terminal_ipc::MobileWatch::Sessions);
    }
    let peer = matches!(operation, crate::agent_execution::Operation::Hook(_))
        .then(|| host.client_standing().peer_pid(client_id))
        .flatten();
    let reply =
        crate::host::agent_execution::process_request_from_peer(host, authority, operation, peer)
            .map_err(agent_acceptance_refusal)?;
    Ok((ServerResponse::Agent(reply), Vec::new(), false))
}
