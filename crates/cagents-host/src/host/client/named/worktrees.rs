//! Removing worktrees, and planning what a removal clears.

use super::*;
use crate::device_service;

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
    use crate::host::agent_execution::terminals::{Act, Outcome, folder_name};
    use crate::host::work::removal::deletion;
    use crate::worktree_deletion::{Reply, Request};
    let request = payload::<Request>(frame)?;
    // Admitted as the Work board's plan and removal: the person deletes a
    // worktree, or an agent with Full approvals.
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
            let act = Act::begin(
                host,
                client_id,
                "remove_worktree",
                folder_name(&confirmed.path),
            );
            let outcome = deletion::delete(host, client_id, &confirmed);
            act.end(match &outcome {
                Ok(Reply::Deleted(_)) => Outcome::Done,
                _ => Outcome::Refused,
            });
            // Wake retention even on partial failure after sessions closed.
            crate::daemon::wake();
            outcome
        }
    };
    let outcome = outcome
        .map_err(|error| ProtocolError::new(ProtocolErrorCode::InvalidRequest, error, false))?;
    reply::<Request>(frame, proof, outcome, Vec::new())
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
        .ok_or_else(|| invalid("The list of branches and pull requests is unavailable".into()))?
        .clearing_plan(host, &request)
        .map_err(invalid)?;
    reply::<crate::work::PlanClearing>(frame, proof, plan, Vec::new())
}

pub(super) fn removal_blocker(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let request = payload::<crate::work::RemovalBlocker>(frame)?;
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
    // Reading occupancy and running processes can wait for an in-flight probe
    // or scan `/proc`, which must not hold the fence that shutdown and upgrades
    // take.
    let caller = crate::host::worktree_removal::RemovalCaller::of_client(host, client_id);
    let invalid =
        |message: String| ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false);
    let blocker = host
        .services()
        .work()
        .ok_or_else(|| invalid("The list of branches and pull requests is unavailable".into()))?
        .removal_blocker_for(host, &request, caller)
        .map_err(invalid)?;
    reply::<crate::work::RemovalBlocker>(frame, proof, blocker, Vec::new())
}

pub(super) fn fetch(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let WorkFetch { scope } = payload::<WorkFetch>(frame)?;
    {
        let gate = control_gate(host);
        let _shared = gate.shared();
        admit_shared_request(
            host,
            client_id,
            &ClientRequest::Work(crate::work::Request::RemovalPlan {
                scope: scope.clone(),
                item: String::new(),
                fetch: true,
            }),
        )?;
    }
    // Fetching can take up to a minute, which must not hold the fence that
    // shutdown and upgrades take.
    let invalid =
        |message: String| ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false);
    host.services()
        .work()
        .ok_or_else(|| invalid("The list of branches and pull requests is unavailable".into()))?
        .fetch_scope(host, &scope)
        .map_err(invalid)?;
    reply::<WorkFetch>(frame, proof, (), Vec::new())
}

/// Admitted as a removal is: it writes outside every checkout there is, which
/// takes the person or an agent with Full approvals.
pub(super) fn restore(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    use crate::host::agent_execution::terminals::{
        Act, Outcome, admit_person_or_full, folder_name,
    };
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
        ensure_request_open(host, &baseline)?;
        ensure_startup_recovery_request(host, &baseline)?;
        admit_person_or_full(host, client_id)?;
        host.worktree_restores().begin()
    };
    // Until it is back, the snapshot's name is all that says which it is.
    let act = Act::begin(
        host,
        client_id,
        "restore_worktree",
        folder_name(std::path::Path::new(&request.snapshot)),
    );
    let restored = crate::host::work::removal::restore::restore(
        &request,
        &crate::repository::CancellationToken::new(),
    );
    match &restored {
        Ok(restored) => act.about(folder_name(&restored.path)).end(Outcome::Done),
        Err(_) => act.end(Outcome::Refused),
    }
    let restored = restored
        .map_err(|error| ProtocolError::new(ProtocolErrorCode::InvalidRequest, error, false))?;
    reply::<crate::work::Restore>(frame, proof, restored, Vec::new())
}
