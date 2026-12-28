//! The Work board and candidates.

use super::*;
use crate::host::agent_execution::terminals::{Act, folder_name};

pub(super) fn candidates(
    host: &SharedHost,
    shared: Option<Shared<'_>>,
    authority: crate::agent_execution::Authority,
    request: crate::candidates::Request,
) -> Result<RequestOutcome, ProtocolError> {
    let candidates = host
        .services()
        .candidates()
        .ok_or_else(|| crate::host::candidates::invalid("Candidates are unavailable"))?;
    // Git discovery runs outside shared control admission. The service
    // reacquires admission before any durable candidate or agent write.
    drop(shared);
    let response = candidates.process(host, authority, request)?;
    Ok((
        ServerResponse::Candidates(Box::new(response)),
        Vec::new(),
        false,
    ))
}

pub(super) fn process(
    host: &SharedHost,
    client_id: ClientId,
    shared: Option<Shared<'_>>,
    request: crate::work::Request,
) -> Result<RequestOutcome, ProtocolError> {
    // Admission was checked above. A board may wait on scans and
    // GitHub for its bound, which must not hold the fence that
    // shutdown and upgrades take.
    drop(shared);
    let work = host.services().work().ok_or_else(|| {
        ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "The list of branches and pull requests is unavailable",
            false,
        )
    })?;
    // Reading the Linear key can have a locked keyring ask the person for its
    // password, so only their own refresh tries again.
    if matches!(request, crate::work::Request::Board { fresh: true, .. })
        && host.client_standing().standing(client_id) == (None, false)
    {
        work.retry_tickets();
    }
    let act = match &request {
        crate::work::Request::Remove(removal) => Some(Act::begin(
            host,
            client_id,
            "remove_worktree",
            // A card is named by its branch, or by its worktree's path.
            match std::path::Path::new(&removal.item) {
                path if path.is_absolute() => folder_name(path),
                _ => removal.item.clone(),
            },
        )),
        _ => None,
    };
    let caller = crate::host::worktree_removal::RemovalCaller::of_client(host, client_id);
    let response = work.process_for(host, caller, request);
    if let Some(act) = act {
        act.end_with(&response);
    }
    let response = response
        .map_err(|message| ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false))?;
    Ok((ServerResponse::Work(response), Vec::new(), false))
}

pub(super) fn watch(
    host: &SharedHost,
    client_id: ClientId,
    shared: Option<Shared<'_>>,
) -> Result<RequestOutcome, ProtocolError> {
    // Like a board read, the first answer may wait on scans.
    drop(shared);
    let work = host.services().work();
    let delivery = host
        .watchers()
        .delivery(client_id)
        .map(|delivery| Arc::downgrade(&delivery));
    let unavailable =
        |message: &str| ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false);
    let work =
        work.ok_or_else(|| unavailable("The list of branches and pull requests is unavailable"))?;
    let delivery = delivery.ok_or_else(|| unavailable("This connection cannot be sent updates"))?;
    let (revision, board) = work
        .watch(host, client_id, delivery)
        .map_err(|message| unavailable(&message))?;
    Ok((
        ServerResponse::Work(crate::work::Response::Watching {
            revision,
            board: Box::new(board),
        }),
        Vec::new(),
        false,
    ))
}

pub(super) fn watch_conversation_pull_requests(
    host: &SharedHost,
    client_id: ClientId,
    shared: Option<Shared<'_>>,
    conversation: TerminalId,
) -> Result<RequestOutcome, ProtocolError> {
    drop(shared);
    let work = host.services().work();
    let delivery = host
        .watchers()
        .delivery(client_id)
        .map(|delivery| Arc::downgrade(&delivery));
    let unavailable =
        |message: &str| ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false);
    let work =
        work.ok_or_else(|| unavailable("The list of branches and pull requests is unavailable"))?;
    let delivery = delivery.ok_or_else(|| unavailable("This connection cannot be sent updates"))?;
    let (revision, pull_requests) =
        work.watch_conversation(host, client_id, conversation, delivery)?;
    Ok((
        ServerResponse::Work(crate::work::Response::WatchingConversation {
            revision,
            pull_requests: Box::new(pull_requests),
        }),
        Vec::new(),
        false,
    ))
}
