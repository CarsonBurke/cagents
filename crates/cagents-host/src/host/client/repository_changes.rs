//! Changes a checkout here for a window on another computer, which can cancel
//! that; see [`crate::device_service::repository_change`].

use super::super::agent_execution::terminals;
use super::*;
use crate::device_service::{
    self,
    repository_change::{Reply, Request},
};
use uuid::Uuid;

/// How long a change waits for a daemon that is closing or updating, which
/// ends sooner or refuses it. This is part of the change's time: the window
/// has two minutes for all of it.
const ADMITTED_WITHIN: Duration = Duration::from_secs(30);

fn refused(message: String) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
}

/// Admitted as the request that makes the same changes to their end, whose
/// admission doesn't depend on which.
fn baseline() -> ClientRequest {
    ClientRequest::DeviceOperation {
        operation: device_service::Operation::Repository(String::new()),
    }
}

pub(super) fn answer(
    host: &SharedHost,
    client_id: ClientId,
    request: &str,
) -> Result<String, ProtocolError> {
    let reply = match Request::decode(request).map_err(refused)? {
        Request::Run { operation, request } => {
            Reply::Answered(run(host, client_id, operation, &request)?)
        }
        Request::Cancel { operation } => {
            // Never waits for the gate, nor for a daemon that is closing: what
            // both wait for may be the very change this stops. Nor has its
            // window authenticated, which waits for the gate; admission checks
            // who it is.
            terminals::admit(host, client_id, &baseline())?;
            Reply::Cancel(host.services().repository_changes().cancel(operation))
        }
    };
    reply
        .encode()
        .map_err(|message| ProtocolError::new(ProtocolErrorCode::Internal, message, false))
}

fn run(
    host: &SharedHost,
    client_id: ClientId,
    operation: Uuid,
    request: &str,
) -> Result<String, ProtocolError> {
    let arrived = Instant::now();
    let baseline = baseline();
    // Only a caller that may make the change may have its name kept.
    terminals::admit(host, client_id, &baseline)?;
    let running = host
        .services()
        .repository_changes()
        .begin(operation)
        .ok_or_else(|| refused("This change is already running.".into()))?;
    let cancellation = running.cancellation();
    let gate = control_gate(host);
    // Held to the end, as for the request that can't be cancelled, so that
    // the daemon doesn't close under Git. A connection that ends doesn't
    // cancel the change.
    let _shared = gate
        .shared_until_while_connected(arrived + ADMITTED_WITHIN, || cancellation.is_cancelled())
        .map_err(|failure| match failure {
            WaitFailure::Busy => control_gate::busy(),
            WaitFailure::Abandoned => refused("It was cancelled before it began.".into()),
        })?;
    admit_shared_request(host, client_id, &baseline)?;
    let asked = host.client_standing().asked(client_id);
    cagents_source_control::device::change(request, asked, cancellation).map_err(refused)
}
