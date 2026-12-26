//! Starting an update for a chat or terminal, and telling where updates stand.

use super::*;
use crate::{
    host::{
        agent_execution::terminals::{Act, Outcome, admit_person_or_full},
        network,
    },
    update::direct::{self, Answer},
};

/// Starts an update for the person or an agent with Full approvals. The worker
/// carries no session's authority and isn't below this service, which would
/// take it for a session. It outlives both the service and whoever asked, but
/// isn't started for somebody who gave up before it could be.
pub(super) fn start(
    host: &SharedHost,
    client_id: ClientId,
    stream: &UnixStream,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    ensure_open(host, None)?;
    let StartUpdate(request) = payload::<StartUpdate>(frame)?;
    {
        // Held only to admit it: finding the release can take a while.
        let gate = control_gate(host);
        let _shared = gate.shared();
        admit_person_or_full(host, client_id)?;
    }
    let subject = match &request.version {
        _ if request.back => "back",
        Some(version) => version,
        None => "newest",
    };
    let act = Act::begin(host, client_id, "start_update", subject.to_owned());
    let answer = if request.back {
        network::back(host, request.version.as_deref())
    } else {
        let version = request.version.as_deref();
        let agent = host.client_standing().acting_for(client_id).is_some();
        abandonment::while_connected(stream, |hung_up| {
            let given_up = || hung_up.is_cancelled();
            network::press(host, version, agent, given_up)
                .unwrap_or_else(|| Answer::of(direct::start(version, given_up)))
        })
    };
    act.end(match &answer {
        Answer::Started(_) | Answer::Switching(_) | Answer::Newest => Outcome::Done,
        Answer::Failed(_) => Outcome::Refused,
    });
    reply::<StartUpdate>(frame, proof, StartUpdateReply(answer), Vec::new())
}

/// Answers once there is something the asker doesn't know yet.
pub(super) fn status(
    host: &SharedHost,
    client_id: ClientId,
    stream: &UnixStream,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    ensure_open(host, None)?;
    let UpdateStatus(question) = payload::<UpdateStatus>(frame)?;
    admit_person_or_full(host, client_id)?;
    crate::host::parting::owes_nothing();
    let board = host.services().update_board();
    let status = abandonment::while_connected(stream, |cancel| board.answer(&question, cancel));
    reply::<UpdateStatus>(frame, proof, UpdateStatusReply(status), Vec::new())
}
