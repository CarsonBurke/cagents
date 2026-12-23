//! Which terminals the daemon hosts, and who is told of them.

use super::*;

pub(super) fn list(
    host: &SharedHost,
    client_id: ClientId,
) -> Result<RequestOutcome, ProtocolError> {
    let terminals = crate::host::state::inventory::list(host, client_id);
    Ok((
        listed_in_one_reply(terminals, LIST_REPLY_LIMIT)?,
        Vec::new(),
        false,
    ))
}

pub(super) fn list_page(
    host: &SharedHost,
    client_id: ClientId,
    after: Option<TerminalId>,
) -> Result<RequestOutcome, ProtocolError> {
    let (terminals, complete) =
        crate::host::state::inventory::next_page(host, client_id, after, LIST_PAGE_BYTES)?;
    Ok((
        ServerResponse::ListedPage {
            terminals,
            complete,
        },
        Vec::new(),
        false,
    ))
}

pub(super) fn terminal_lineage(
    host: &SharedHost,
    lineage: uuid::Uuid,
    source: Box<crate::model::TerminalSession>,
) -> Result<RequestOutcome, ProtocolError> {
    let evidence = host
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .terminal_lineage(lineage, &source)?;
    Ok((ServerResponse::TerminalLineage(evidence), Vec::new(), false))
}

pub(super) fn resident_terminals(host: &SharedHost) -> Result<RequestOutcome, ProtocolError> {
    let (terminals, transcripts) = host
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .resident_terminals();
    Ok((
        resident_in_one_reply(
            ServerResponse::ResidentTerminals {
                terminals,
                transcripts,
            },
            LIST_REPLY_LIMIT,
        )?,
        Vec::new(),
        false,
    ))
}

pub(super) fn watch_mobile(
    host: &SharedHost,
    client_id: ClientId,
    topic: crate::terminal_ipc::MobileWatch,
) -> Result<RequestOutcome, ProtocolError> {
    host.watch_mobile(client_id, topic)?;
    Ok((ServerResponse::Accepted, Vec::new(), false))
}

pub(super) fn register_mobile_bridge(
    host: &SharedHost,
    client_id: ClientId,
    endpoints: crate::terminal_ipc::MobileBridgeEndpoints,
) -> Result<RequestOutcome, ProtocolError> {
    host.watchers().register_mobile_bridge(client_id, endpoints);
    Ok((ServerResponse::Accepted, Vec::new(), false))
}

pub(super) fn mobile_bridges(
    host: &SharedHost,
    client_id: ClientId,
    include_endpoints: bool,
) -> Result<RequestOutcome, ProtocolError> {
    let (count, endpoints) = host.watchers().mobile_bridges(client_id, include_endpoints);
    Ok((
        ServerResponse::MobileBridges { count, endpoints },
        Vec::new(),
        false,
    ))
}

pub(super) fn watch_terminals(
    host: &SharedHost,
    client_id: ClientId,
) -> Result<RequestOutcome, ProtocolError> {
    host.watchers().watch_terminals(client_id);
    Ok((ServerResponse::Accepted, Vec::new(), false))
}

pub(super) fn captured_removal_basis(
    host: &SharedHost,
    capture: crate::workspace_model::views::CapturedTerminalSource,
) -> Result<RequestOutcome, ProtocolError> {
    let writer = crate::host::workspace::writer(host)?;
    let mut registry = writer.lock().unwrap_or_else(|p| p.into_inner());
    let admission = registry
        .source_admission()
        .map_err(|error| ProtocolError::new(ProtocolErrorCode::Internal, error, true))?;
    admission
        .validate(&capture)
        .map_err(|_| source_cleanup_conflict())?;
    let crate::model::CardKind::Terminal(source) = &capture.before.kind else {
        return Err(source_cleanup_conflict());
    };
    let basis = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .terminal_removal_basis_for(source, source_cleanup_conflict)?;
    Ok((
        ServerResponse::TerminalRemovalBasis(basis),
        Vec::new(),
        false,
    ))
}

pub(super) fn removal_basis(
    host: &SharedHost,
    source: crate::model::TerminalSession,
) -> Result<RequestOutcome, ProtocolError> {
    let basis = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .terminal_removal_basis(&source)?;
    Ok((
        ServerResponse::TerminalRemovalBasis(basis),
        Vec::new(),
        false,
    ))
}

pub(super) fn reserve_terminal_ids(host: &SharedHost) -> Result<RequestOutcome, ProtocolError> {
    let internal = |error| ProtocolError::new(ProtocolErrorCode::Internal, error, true);
    let registry = crate::host::agent_execution::registry(host).map_err(internal)?;
    let ids = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .reserve_terminal_ids()
        .map_err(internal)?;
    Ok((ServerResponse::TerminalIdsReserved(ids), Vec::new(), false))
}
