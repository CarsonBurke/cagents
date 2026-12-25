//! Starting an update for a chat or terminal, and telling where updates stand.

use super::*;
use crate::{
    host::agent_execution::terminals::{Act, Outcome, admit_person_or_full},
    update::direct::{self, Answer},
};

/// Starts an update for the person or an agent with Full approvals. The worker
/// is this service's child, so it carries no session's authority, and it
/// outlives both the service and the session that asked.
pub(super) fn start(
    host: &SharedHost,
    client_id: ClientId,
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
    let subject = request.version.as_deref().unwrap_or("newest").to_owned();
    let act = Act::begin(host, client_id, "start_update", subject);
    let answer = Answer::of(direct::start(request.version.as_deref()));
    act.end(match &answer {
        Answer::Started(_) | Answer::Newest => Outcome::Done,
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
    let board = host.services().update_board();
    let until = Instant::now() + question.hold();
    let status = abandonment::while_connected(stream, |cancel| {
        board.wait(question.known.as_ref(), cancel, until)
    });
    reply::<UpdateStatus>(frame, proof, UpdateStatusReply(status), Vec::new())
}
