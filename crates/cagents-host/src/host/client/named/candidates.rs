//! Candidates, their items and their steward.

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

pub(super) fn steward(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let mut request = payload::<CandidateSteward>(frame)?;
    if request.authority.presenter().is_none()
        && let Some(presenter) = host.client_standing().presenter(client_id)
    {
        request.authority.presented_by(presenter);
    }
    let candidates = match &request.request {
        crate::candidates::StewardRequest::Status { .. }
        | crate::candidates::StewardRequest::History { .. } => candidate_reader(host, client_id)?,
        crate::candidates::StewardRequest::Queue { .. }
        | crate::candidates::StewardRequest::Cancel { .. }
        | crate::candidates::StewardRequest::Retry { .. }
        | crate::candidates::StewardRequest::ApplyToBacklog { .. } => {
            candidate_writer(host, client_id, &request.authority)?
        }
    };
    let response = candidates.process_steward(host, request.authority, request.request)?;
    reply::<CandidateSteward>(frame, proof, CandidateStewardReply(response), Vec::new())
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
        | ItemRequest::Give { .. }
        | ItemRequest::Seen { .. } => candidate_writer(host, client_id, &request.authority)?,
    };
    let records = candidates.process_items(host, request.authority, request.request)?;
    reply::<CandidateItems>(frame, proof, CandidateItemsReply(records), Vec::new())
}
