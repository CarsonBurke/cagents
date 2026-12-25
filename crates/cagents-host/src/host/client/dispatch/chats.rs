//! Native chat requests, and closing a chat in the background.

use super::*;

pub(super) fn begin_close(
    host: &SharedHost,
    shared: &Option<Shared<'_>>,
    receipt: uuid::Uuid,
    session: crate::chat::Session,
    stream: Option<&UnixStream>,
) -> Result<RequestOutcome, ProtocolError> {
    let journal = crate::host::chat::background_close::journal(host)?;
    let admission = shared
        .as_ref()
        .expect("chat close has shared admission")
        .retain(control_gate(host));
    journal.begin(host, receipt, session, admission, || {
        stream.is_some_and(|stream| request_abandoned(stream, true))
    })?;
    Ok((ServerResponse::Accepted, Vec::new(), false))
}

pub(super) fn read_close(
    host: &SharedHost,
    shared: Option<Shared<'_>>,
    receipt: uuid::Uuid,
) -> Result<RequestOutcome, ProtocolError> {
    drop(shared);
    let journal = crate::host::chat::background_close::journal(host)?;
    Ok((
        ServerResponse::ChatCloseOutcome(journal.read(receipt)?),
        Vec::new(),
        false,
    ))
}

pub(super) fn acknowledge_close(
    host: &SharedHost,
    receipt: uuid::Uuid,
) -> Result<RequestOutcome, ProtocolError> {
    let journal = crate::host::chat::background_close::journal(host)?;
    journal.acknowledge(receipt)?;
    Ok((ServerResponse::Accepted, Vec::new(), false))
}

pub(super) fn close_retained(
    host: &SharedHost,
    session: crate::chat::Session,
) -> Result<RequestOutcome, ProtocolError> {
    crate::host::chat::close_retained_from_pane(host, &session).map_err(|message| {
        ProtocolError::new(ProtocolErrorCode::TerminalUnavailable, message, true)
    })?;
    // Only a person's close asks this of a conversation that isn't running.
    crate::host::agent_execution::continuation::closed_for_good(host, session.id);
    Ok((ServerResponse::Accepted, Vec::new(), false))
}

pub(super) fn lost_processes(
    host: &SharedHost,
    session: crate::chat::Session,
    end: Vec<crate::terminal_ipc::ProcessStart>,
) -> Result<RequestOutcome, ProtocolError> {
    let processes = crate::host::chat::lost_processes(host, &session, &end).map_err(|message| {
        ProtocolError::new(ProtocolErrorCode::TerminalUnavailable, message, true)
    })?;
    Ok((
        ServerResponse::ChatLostProcesses { processes },
        Vec::new(),
        false,
    ))
}

pub(super) fn process(
    host: &SharedHost,
    client_id: ClientId,
    shared: &mut Option<Shared<'_>>,
    request: ClientRequest,
) -> Result<RequestOutcome, ProtocolError> {
    let response = crate::host::chat::process_admitted(host, client_id, request, shared)?;
    let extras = chat_attachment_extras(host, &response);
    Ok((response, extras, false))
}
