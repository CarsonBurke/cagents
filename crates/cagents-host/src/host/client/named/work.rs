//! Which session holds each card of the Work board, what became of its pull
//! requests' problems, one card in full, and merging a pull request.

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

/// Asks about merging a pull request, or merges it, for the person or an agent
/// with Full approvals. Any other agent is refused before GitHub is asked
/// anything.
pub(super) fn merge(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    use crate::{
        github::merging::{Reply, Request},
        host::agent_execution::terminals::{Act, Outcome, admit_person_or_full},
    };
    let asked = std::time::Instant::now();
    ensure_open(host, None)?;
    let MergePullRequest(request) = payload::<MergePullRequest>(frame)?;
    {
        // Held only to admit it: GitHub can take minutes to answer.
        let gate = control_gate(host);
        let _shared = gate.shared();
        admit_person_or_full(host, client_id)?;
    }
    let work = host.services().work().ok_or_else(|| {
        ProtocolError::new(
            ProtocolErrorCode::Internal,
            "the Work service is not running",
            true,
        )
    })?;
    // Asking changes nothing, so only a merge is an act.
    let act = match &request {
        Request::Ask(_) => None,
        Request::Merge(confirmed) => {
            let key = &confirmed.pull_request;
            Some(Act::begin(
                host,
                client_id,
                "merge_pull_request",
                format!(
                    "{}/{}#{}",
                    key.repository.owner, key.repository.name, key.number
                ),
            ))
        }
    };
    let answer = work.merging(request, asked);
    if let Some(act) = act {
        act.end(match &answer {
            Reply::Merged { .. } => Outcome::Done,
            Reply::Failed(_) => Outcome::Refused,
            Reply::Unknown(_) | Reply::Question(_) => Outcome::Unknown,
        });
    }
    reply::<MergePullRequest>(frame, proof, MergePullRequestReply(answer), Vec::new())
}
