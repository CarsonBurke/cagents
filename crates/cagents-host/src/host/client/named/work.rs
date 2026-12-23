//! Which session holds each card of the Work board, what became of its pull
//! requests' problems, and one card in full.

use super::*;

pub(super) fn holders(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let WorkHolders { scope } = payload::<WorkHolders>(frame)?;
    let holders = work_reader(host, client_id, &scope)?
        .held(host, &scope)
        .map_err(|message| ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false))?;
    reply::<WorkHolders>(frame, proof, WorkHoldersReply(holders), Vec::new())
}

pub(super) fn sent_back(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let WorkSentBack { scope } = payload::<WorkSentBack>(frame)?;
    let sent = work_reader(host, client_id, &scope)?
        .sent_back(host, &scope)
        .map_err(|message| ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false))?;
    reply::<WorkSentBack>(frame, proof, WorkSentBackReply(sent), Vec::new())
}

pub(super) fn show(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    use crate::agent_execution::Origin;
    let WorkShow { authority, asked } = payload::<WorkShow>(frame)?;
    let mut shown = work_reader(host, client_id, &asked.scope)?
        .show(host, &asked)
        .map_err(|message| ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false))?;
    shown.asker = match crate::host::agent_execution::caller(host, &authority) {
        Ok((Origin::Child { parent }, _)) => Some(parent),
        _ => None,
    };
    reply::<WorkShow>(frame, proof, WorkShowReply(shown), Vec::new())
}
