//! Candidates and their items.

use super::*;

pub(super) fn revision(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    payload::<CandidateRevision>(frame)?;
    let candidates = candidate_reader(host, client_id)?;
    reply::<CandidateRevision>(frame, proof, candidates.revision(host), Vec::new())
}

pub(super) fn list(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let request = payload::<CandidateList>(frame)?;
    let candidates = candidate_reader(host, client_id)?;
    let page = candidates.list_filtered(host, request.filter, request.before, request.limit)?;
    reply::<CandidateList>(frame, proof, page, Vec::new())
}

pub(super) fn items(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    use crate::candidates::items::ItemRequest;
    let mut request = payload::<CandidateItems>(frame)?;
    if request.authority.presenter().is_none()
        && let Some(presenter) = host.client_standing().presenter(client_id)
    {
        request.authority.presented_by(presenter);
    }
    let candidates = match &request.request {
        ItemRequest::Read { .. } | ItemRequest::Waiting { .. } => {
            candidate_reader(host, client_id)?
        }
        ItemRequest::Comment { .. }
        | ItemRequest::Reword { .. }
        | ItemRequest::Remove { .. }
        | ItemRequest::Give { .. } => {
            candidate_writer(host, client_id, &request.authority, reviewing())?
        }
        ItemRequest::Seen { .. } => {
            let looking = crate::candidates::Request::MarkViewed {
                id: uuid::Uuid::nil(),
                through_ms: 0,
            };
            candidate_writer(host, client_id, &request.authority, looking)?
        }
    };
    let records = candidates.process_items(host, request.authority, request.request)?;
    reply::<CandidateItems>(frame, proof, CandidateItemsReply(records), Vec::new())
}

pub(super) fn steward(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    use crate::candidates::steward::Request;
    let mut request = payload::<StewardQueue>(frame)?;
    if request.authority.presenter().is_none()
        && let Some(presenter) = host.client_standing().presenter(client_id)
    {
        request.authority.presented_by(presenter);
    }
    match &request.request {
        Request::Read => candidate_reader(host, client_id)?,
        Request::Mark { .. } | Request::Move { .. } | Request::Remove { .. } => {
            candidate_writer(host, client_id, &request.authority, reviewing())?
        }
    };
    let queue =
        crate::host::candidates::steward::process(host, &request.authority, request.request)?;
    reply::<StewardQueue>(frame, proof, StewardQueueReply(queue), Vec::new())
}

/// The baseline request whose admission every write takes that the person and
/// agents with Full approvals make.
fn reviewing() -> crate::candidates::Request {
    crate::candidates::Request::EnsureChannel {
        id: uuid::Uuid::nil(),
    }
}
