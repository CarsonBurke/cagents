//! Changes a checkout here for a window on another computer, which can cancel
//! that; see [`crate::device_service::repository_change`].

use super::super::agent_execution::terminals;
use super::*;
use crate::{
    device_service::{
        self,
        repository_change::{Reply, Request},
    },
    host::{repository_changes::Running, worktree_removal},
    process::{CancellationToken, ProcessFailureKind},
    repository::{
        ExistingPrCheckoutPlan, RepositoryReply, RepositoryRequest, ReviewFailure,
        VerifiedPrCheckout,
    },
};
use std::path::Path;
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
        Request::CheckOut { operation, plan } => {
            Reply::CheckedOut(Box::new(check_out(host, client_id, operation, &plan)?))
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

/// Names a change that `baseline` admits, so that it can be cancelled. Only a
/// caller that may make the change may have its name kept.
fn begin(
    host: &SharedHost,
    client_id: ClientId,
    operation: Uuid,
    baseline: &ClientRequest,
) -> Result<Running, ProtocolError> {
    terminals::admit(host, client_id, baseline)?;
    host.services()
        .repository_changes()
        .begin(operation)
        .ok_or_else(|| refused("This change is already running.".into()))
}

/// Admission for a change that `arrived` then and may be cancelled meanwhile.
/// A connection that ends doesn't cancel it.
fn enter<'gate>(
    gate: &'gate ControlGate,
    arrived: Instant,
    cancellation: &CancellationToken,
) -> Result<Shared<'gate>, ProtocolError> {
    gate.shared_until_while_connected(arrived + ADMITTED_WITHIN, || cancellation.is_cancelled())
        .map_err(|failure| match failure {
            WaitFailure::Busy => control_gate::busy(),
            WaitFailure::Abandoned => refused("It was cancelled before it began.".into()),
        })
}

fn run(
    host: &SharedHost,
    client_id: ClientId,
    operation: Uuid,
    request: &str,
) -> Result<String, ProtocolError> {
    if let Ok(review) = serde_json::from_str::<RepositoryRequest>(request)
        && review.fetches_for_review()
    {
        return fetch_for_review(host, client_id, operation, request, review.worktree());
    }
    let arrived = Instant::now();
    let baseline = baseline();
    let running = begin(host, client_id, operation, &baseline)?;
    let gate = control_gate(host);
    // Held to the end, as for the request that can't be cancelled, so that
    // the daemon doesn't close under Git.
    let _shared = enter(&gate, arrived, running.cancellation())?;
    admit_shared_request(host, client_id, &baseline)?;
    let asked = host.client_standing().asked(client_id);
    cagents_source_control::device::change(request, asked, running.cancellation()).map_err(refused)
}

/// Unlike [`run`], leaves the gate while Git works: the fetch can take minutes,
/// and closing a terminal or removing another worktree needs the gate to
/// itself. A daemon that ends, or a removal of this worktree, ends the fetch.
fn fetch_for_review(
    host: &SharedHost,
    client_id: ClientId,
    operation: Uuid,
    request: &str,
    worktree: &Path,
) -> Result<String, ProtocolError> {
    let arrived = Instant::now();
    let baseline = baseline();
    let running = begin(host, client_id, operation, &baseline)?;
    let fetching = {
        let gate = control_gate(host);
        let _shared = enter(&gate, arrived, running.cancellation())?;
        admit_shared_request(host, client_id, &baseline)?;
        if worktree_removal::removing(host, worktree)? {
            return Err(refused(worktree_removal::ENDED_FETCH.into()));
        }
        host.services()
            .repository_changes()
            .fetch(&running, worktree.to_owned())
    };
    let asked = host.client_standing().asked(client_id);
    let reply = cagents_source_control::device::change(request, asked, running.cancellation())
        .map_err(refused)?;
    match fetching.ended() {
        // One that finished all the same is an answer.
        Some(why) if was_cancelled(&reply) => Err(refused(why.into())),
        _ => Ok(reply),
    }
}

fn was_cancelled(reply: &str) -> bool {
    matches!(
        serde_json::from_str(reply).map(RepositoryReply::into_review),
        Ok(Ok(Err(ReviewFailure::Process(failure))))
            if failure.kind == ProcessFailureKind::Cancelled
    )
}

/// Unlike [`run`], leaves the gate while Git works: a fetch can take minutes,
/// and a running checkout refuses a shutdown or an upgrade by itself.
fn check_out(
    host: &SharedHost,
    client_id: ClientId,
    operation: Uuid,
    plan: &ExistingPrCheckoutPlan,
) -> Result<VerifiedPrCheckout, ProtocolError> {
    let arrived = Instant::now();
    let baseline = worktree_creation::changing(&plan.request().repository);
    let running = begin(host, client_id, operation, &baseline)?;
    let _checkout = {
        let gate = control_gate(host);
        let _shared = enter(&gate, arrived, running.cancellation())?;
        admit_shared_request(host, client_id, &baseline)?;
        host.services().repository_changes().check_out()
    };
    crate::worktree_creation::reconcile_pull_request(plan, running.cancellation()).map_err(refused)
}
