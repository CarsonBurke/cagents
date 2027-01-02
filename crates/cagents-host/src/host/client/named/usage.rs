//! What conversations used.

use super::*;

pub(super) fn report(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    use crate::agent_execution::{Operation, directory::Scope};
    let UsageReport { authority, query } = payload::<UsageReport>(frame)?;
    let refused =
        |message: String| ProtocolError::new(ProtocolErrorCode::PermissionDenied, message, false);
    // It covers what was done outside cagents too, and where this computer
    // keeps its accounts, which another computer's agents have no need of.
    if crate::host::device_trust::peer_origin(host, &authority).is_some() {
        return Err(refused(
            "An agent can't read what another computer used. Ask the person to run `cagents usage`."
                .into(),
        ));
    }
    crate::host::agent_execution::caller(host, &authority).map_err(refused)?;
    {
        let gate = control_gate(host);
        let _shared = gate.shared();
        // It names the same sessions as listing all of them does.
        admit_shared_request(
            host,
            client_id,
            &ClientRequest::Agent {
                authority,
                operation: Operation::SessionsWithPlacement(Scope::All),
            },
        )?;
    }
    // The connection runs on a blocking thread, and the counts have a file of
    // their own, so adding them up needs no admission lock.
    let report = crate::host::agent_execution::usage::report(host, &query)
        .map_err(|message| ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false))?;
    reply::<UsageReport>(frame, proof, UsageReportReply(report), Vec::new())
}
