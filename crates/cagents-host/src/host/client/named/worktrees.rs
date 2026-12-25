//! Removing worktrees, and planning what a removal clears.

use super::*;
use crate::device_service;
use crate::terminal_ipc::named::{JudgeWorktree, JudgedWorktree, WorktreeUpkeepReply};

pub(super) fn remove(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    use crate::host::work::removal::discards;
    use device_service::worktree_removal::{CheckOutcome, Reply, Request};
    let request = payload::<Request>(frame)?;
    let baseline = match &request {
        Request::Check { root, name } => ClientRequest::DeviceOperation {
            operation: device_service::Operation::Git {
                root: root.clone(),
                operation: device_service::GitOperation::CheckWorktreeRemoval {
                    name: name.clone(),
                },
            },
        },
        Request::Remove {
            root,
            name,
            close_sessions,
            ..
        } => ClientRequest::DeviceOperation {
            operation: device_service::Operation::Git {
                root: root.clone(),
                operation: if *close_sessions {
                    device_service::GitOperation::CloseAndRemoveWorktree { name: name.clone() }
                } else {
                    device_service::GitOperation::RemoveWorktree { name: name.clone() }
                },
            },
        },
    };
    ensure_request_open(host, &baseline)?;
    ensure_startup_recovery_request(host, &baseline)?;
    let gate = control_gate(host);
    let shared = gate.shared();
    admit_shared_request(host, client_id, &baseline)?;
    match request {
        Request::Check { root, name } => {
            // `check_worktree_removal` reads only the filesystem and
            // Git; drop shared admission before blocking on Git or
            // `mutation_lock` so exclusive control writers do not wait.
            drop(shared);
            let outcome = device_service::check_worktree_removal(root, &name).map_err(|error| {
                ProtocolError::new(ProtocolErrorCode::InvalidRequest, error, false)
            })?;
            let outcome = match outcome {
                CheckOutcome::Removable(checkout) => {
                    match discards::ensure_none_for_older_window(&checkout.checkout_path) {
                        Ok(()) => CheckOutcome::Removable(checkout),
                        Err(refusal) => CheckOutcome::Refused(refusal),
                    }
                }
                refused => refused,
            };
            reply::<Request>(frame, proof, Reply::Checked(outcome), Vec::new())
        }
        Request::Remove {
            root,
            name,
            expected,
            close_sessions,
        } => {
            // Release shared control admission before installing the
            // worktree reservation, which takes the exclusive gate.
            drop(shared);
            let result = project_sessions::remove_worktree(
                host,
                client_id,
                root,
                &name,
                close_sessions,
                Some(&expected),
            );
            // Wake retention even on partial failure after sessions closed.
            crate::daemon::wake();
            result?;
            reply::<Request>(frame, proof, Reply::Removed, Vec::new())
        }
    }
}

pub(super) fn delete(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
    negotiated: Capabilities,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    use crate::host::work::removal::deletion;
    use crate::worktree_deletion::{Reply, Request};
    let request = payload::<Request>(frame)?;
    // Admitted as the Work board's plan and removal: only a person
    // deletes a worktree.
    let baseline = ClientRequest::Work(match &request {
        Request::Review { .. } => crate::work::Request::RemovalPlan {
            scope: crate::work::Scope::All,
            item: String::new(),
            fetch: false,
        },
        Request::Delete(confirmed) => {
            crate::work::Request::Remove(Box::new(crate::work::Removal {
                scope: crate::work::Scope::All,
                item: String::new(),
                token: confirmed.token.clone(),
                keep: crate::work::Keep::Snapshot,
                delete_branch: confirmed.delete_branch,
            }))
        }
    });
    ensure_request_open(host, &baseline)?;
    ensure_startup_recovery_request(host, &baseline)?;
    let gate = control_gate(host);
    let shared = gate.shared();
    admit_shared_request(host, client_id, &baseline)?;
    // Reading the content can take minutes, and the reservation a
    // deletion installs takes the exclusive gate.
    drop(shared);
    let outcome = match request {
        Request::Review { repository, path } => {
            deletion::review(host, client_id, &repository, &path)
                .map(|review| Reply::Reviewed(Box::new(review.readable_by(negotiated))))
        }
        Request::Delete(confirmed) => {
            let outcome = deletion::delete(host, client_id, &confirmed);
            // Wake retention even on partial failure after sessions closed.
            crate::daemon::wake();
            outcome
        }
    };
    let outcome = outcome
        .map_err(|error| ProtocolError::new(ProtocolErrorCode::InvalidRequest, error, false))?;
    reply::<Request>(frame, proof, outcome, Vec::new())
}

pub(super) fn upkeep(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
    negotiated: Capabilities,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let answer = match payload::<WorktreeUpkeep>(frame)? {
        WorktreeUpkeep::Judge(request) => {
            WorktreeUpkeepReply::Judged(judge(host, client_id, request, negotiated)?)
        }
        WorktreeUpkeep::Finished(request) => {
            WorktreeUpkeepReply::Finished(finished_deletions(host, client_id, &request)?)
        }
        WorktreeUpkeep::Staying => WorktreeUpkeepReply::Staying(staying(host, client_id)?),
    };
    reply::<WorktreeUpkeep>(frame, proof, answer, Vec::new())
}

/// Admitted as the Work board's plan is: both only read.
fn judge(
    host: &SharedHost,
    client_id: ClientId,
    request: JudgeWorktree,
    negotiated: Capabilities,
) -> Result<JudgedWorktree, ProtocolError> {
    let baseline = ClientRequest::Work(match &request {
        JudgeWorktree::Review { .. } => crate::work::Request::RemovalPlan {
            scope: crate::work::Scope::All,
            item: String::new(),
            fetch: false,
        },
        JudgeWorktree::Plan { scope, item, fetch } => crate::work::Request::RemovalPlan {
            scope: scope.clone(),
            item: item.clone(),
            fetch: *fetch,
        },
    });
    ensure_request_open(host, &baseline)?;
    ensure_startup_recovery_request(host, &baseline)?;
    {
        let gate = control_gate(host);
        let _shared = gate.shared();
        admit_shared_request(host, client_id, &baseline)?;
    }
    // Reading the content can take minutes, which must not hold the
    // fence that shutdown and upgrades take.
    match request {
        JudgeWorktree::Review { repository, path } => {
            crate::host::work::removal::deletion::review(host, client_id, &repository, &path).map(
                |mut review| {
                    let judgement = review.judgement.take();
                    JudgedWorktree::Review(Box::new(review.readable_by(negotiated)), judgement)
                },
            )
        }
        JudgeWorktree::Plan { scope, item, fetch } => host
            .services()
            .work()
            .ok_or_else(|| "The Work board is unavailable".to_owned())
            .and_then(|work| work.judged_removal_plan(host, &scope, &item, fetch))
            .map(|(plan, judgement)| JudgedWorktree::Plan(Box::new(plan), judgement)),
    }
    .map_err(|error| ProtocolError::new(ProtocolErrorCode::InvalidRequest, error, false))
}

pub(super) fn plan_clearing(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let request = payload::<crate::work::PlanClearing>(frame)?;
    {
        let gate = control_gate(host);
        let _shared = gate.shared();
        admit_shared_request(
            host,
            client_id,
            &ClientRequest::Work(crate::work::Request::RemovalPlan {
                scope: request.scope.clone(),
                item: request.item.clone(),
                fetch: false,
            }),
        )?;
    }
    // Reading the content can take minutes, which must not hold the
    // fence that shutdown and upgrades take.
    let invalid =
        |message: String| ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false);
    let plan = host
        .services()
        .work()
        .ok_or_else(|| invalid("The Work board is unavailable".into()))?
        .clearing_plan(host, &request)
        .map_err(invalid)?;
    reply::<crate::work::PlanClearing>(frame, proof, plan, Vec::new())
}

/// Admitted as the list of snapshots, which these are taken from.
fn finished_deletions(
    host: &SharedHost,
    client_id: ClientId,
    request: &crate::work::FinishedDeletions,
) -> Result<crate::work::FinishedListing, ProtocolError> {
    {
        let gate = control_gate(host);
        let _shared = gate.shared();
        admit_shared_request(
            host,
            client_id,
            &ClientRequest::Work(crate::work::Request::Snapshots {
                scope: request.scope.clone(),
            }),
        )?;
    }
    let invalid =
        |message: String| ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false);
    host.services()
        .work()
        .ok_or_else(|| invalid("The Work board is unavailable".into()))?
        .finished_deletions(host, &request.scope)
        .map_err(invalid)
}

/// Admitted as reading the Work board is, which shows the same worktrees.
fn staying(host: &SharedHost, client_id: ClientId) -> Result<crate::work::Staying, ProtocolError> {
    {
        let gate = control_gate(host);
        let _shared = gate.shared();
        admit_shared_request(
            host,
            client_id,
            &ClientRequest::Work(crate::work::Request::Board {
                scope: crate::work::Scope::All,
                fresh: false,
            }),
        )?;
    }
    let invalid =
        |message: String| ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false);
    host.services()
        .work()
        .ok_or_else(|| invalid("The Work board is unavailable".into()))?
        .staying()
        .map_err(invalid)
}

/// Admitted as a removal is: it writes outside every checkout there is, which
/// an agent has its own shell for.
pub(super) fn restore(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let request = payload::<crate::work::Restore>(frame)?;
    let baseline = ClientRequest::Work(crate::work::Request::Remove(Box::new(
        crate::work::Removal {
            scope: crate::work::Scope::All,
            item: String::new(),
            token: String::new(),
            keep: crate::work::Keep::Snapshot,
            delete_branch: false,
        },
    )));
    ensure_request_open(host, &baseline)?;
    ensure_startup_recovery_request(host, &baseline)?;
    // Checking out a large repository can take minutes, which must not hold
    // the fence that shutdown and upgrades take. They are refused instead.
    let _restoring = {
        let gate = control_gate(host);
        let _shared = gate.shared();
        admit_shared_request(host, client_id, &baseline)?;
        host.worktree_restores().begin()
    };
    let restored = crate::host::work::removal::restore::restore(
        &request,
        &crate::repository::CancellationToken::new(),
    )
    .map_err(|error| ProtocolError::new(ProtocolErrorCode::InvalidRequest, error, false))?;
    reply::<crate::work::Restore>(frame, proof, restored, Vec::new())
}
