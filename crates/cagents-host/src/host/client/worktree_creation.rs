//! Serves [`crate::worktree_creation::Request`] to a window on another
//! computer.

use super::super::agent_execution::terminals::{Guardrail, admit_person_only};
use super::*;
use crate::{
    device_service::{self, GitOperation},
    process::CancellationToken,
    worktree_creation::{self, FOLLOW, Reply, Request},
    worktree_setup::SetupPreparation,
};
use std::path::Path;

/// The most an answer can take of the frame it goes in: a repository can
/// have any number of branches.
const MAX_REPLY_BYTES: usize = crate::terminal_ipc::MAX_FRAME_BYTES - 64 * 1024;

/// Admitted as the ordinary device operation that does the same to the same
/// repository, so whoever may not create a worktree there may not here.
fn baseline(request: &Request, root: &Path) -> ClientRequest {
    if request.changes() {
        return changing(root);
    }
    ClientRequest::DeviceOperation {
        operation: device_service::Operation::Git {
            root: root.to_owned(),
            operation: GitOperation::Worktrees,
        },
    }
}

/// [`baseline`] of a request that changes the repository at `root`.
pub(super) fn changing(root: &Path) -> ClientRequest {
    ClientRequest::DeviceOperation {
        operation: device_service::Operation::Git {
            root: root.to_owned(),
            operation: GitOperation::CreateWorktree {
                name: String::new(),
                branch: String::new(),
            },
        },
    }
}

fn root(request: &Request) -> &Path {
    match request {
        Request::Project { repository }
        | Request::Branches { repository }
        | Request::Compare { repository, .. } => repository,
        Request::Trust { primary, .. } | Request::PrepareSetup { primary, .. } => primary,
        Request::Resolve { input, .. } => &input.repository,
        Request::Start { request, .. } => &request.repository,
        Request::PreparePullRequest(target) => &target.repository,
        Request::ReconcilePullRequest(plan) => &plan.request().repository,
        // Names a creation rather than a repository.
        Request::Follow { .. } | Request::Cancel { .. } | Request::Operations { .. } => {
            Path::new("/")
        }
    }
}

pub(super) fn answer(
    host: &SharedHost,
    client_id: ClientId,
    stream: &UnixStream,
    request: &str,
) -> Result<String, ProtocolError> {
    let refused =
        |message: String| ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false);
    let request = Request::decode(request).map_err(refused)?;
    let baseline = baseline(&request, root(&request));
    {
        let gate = control_gate(host);
        let _shared = gate.shared();
        admit_shared_request(host, client_id, &baseline)?;
    }
    if matches!(request, Request::Trust { .. }) {
        admit_person_only(host, client_id, Guardrail::WorktreeSetup)?;
    }
    // Git can take minutes, which must not hold the fence that shutdown and
    // upgrades take. A running creation refuses those itself.
    let creations = host.services().worktree_creations();
    let reply = match request {
        Request::Start {
            request,
            consent,
            issue,
        } => {
            creations.open().map_err(refused)?;
            // Admitted again with its registration, so a shutdown admitted
            // meanwhile refuses it and a later one sees it running.
            let gate = control_gate(host);
            let _shared = gate.shared();
            admit_shared_request(host, client_id, &baseline)?;
            // One that was held up on a stalled link and given up on since.
            if request_abandoned(stream, true) {
                return Err(refused("The window that asked for it is gone.".into()));
            }
            creations
                .start(*request, consent, issue)
                .map(Reply::Progress)
        }
        Request::Follow { operation, seen } => abandonment::while_connected(stream, |cancel| {
            creations.follow(operation, seen, Instant::now() + FOLLOW, cancel)
        })
        .map(Reply::Progress),
        Request::Cancel { operation } => creations.cancel(operation).map(Reply::Progress),
        Request::Operations { settled } => creations.operations(settled).map(Reply::Operations),
        Request::PrepareSetup { operation, .. } => {
            // A window whose connection dropped asks again while its first
            // request may still be copying files.
            let taken = abandonment::while_connected(stream, |cancel| {
                creations.take_setup(operation, cancel)
            });
            if let Some(taken) = taken {
                let preparing = creations.preparing(operation);
                let prepared = carry_out(request, preparing.token());
                // Only the answer says which commands the window is to run. A
                // person who cancelled it wants no other window to go on.
                if request_abandoned(stream, true) && !preparing.token().is_cancelled() {
                    taken.give_back();
                }
                prepared
            } else {
                Ok(Reply::SetupPrepared(Box::new(SetupPreparation {
                    skipped: true,
                    ..Default::default()
                })))
            }
        }
        // Both run to their end without their window, since half of either
        // would be left for a person to sort out.
        Request::Trust { .. } => carry_out(request, &CancellationToken::new()),
        // From a window that can't cancel one; see `repository_changes`.
        Request::ReconcilePullRequest(_) => {
            let _checkout = {
                let gate = control_gate(host);
                let _shared = gate.shared();
                admit_shared_request(host, client_id, &baseline)?;
                host.services().repository_changes().check_out()
            };
            carry_out(request, &CancellationToken::new())
        }
        Request::Project { .. }
        | Request::Branches { .. }
        | Request::Compare { .. }
        | Request::Resolve { .. }
        | Request::PreparePullRequest(_) => {
            abandonment::while_connected(stream, |cancel| carry_out(request, cancel))
        }
    };
    reply
        .and_then(|reply| reply.encode())
        .and_then(|reply| {
            if reply.len() > MAX_REPLY_BYTES {
                return Err("There is more of this than fits in one answer.".into());
            }
            Ok(reply)
        })
        .map_err(refused)
}

/// The steps that keep nothing in the daemon.
fn carry_out(request: Request, cancel: &CancellationToken) -> Result<Reply, String> {
    match request {
        Request::Project { repository } => Ok(Reply::Project(Box::new(
            worktree_creation::project(&repository, managed_directory(), cancel),
        ))),
        Request::Branches { repository } => worktree_creation::branches(&repository, cancel)
            .map(|branches| Reply::Branches(Box::new(branches))),
        Request::Compare {
            repository,
            commit,
            with,
        } => worktree_creation::compare(&repository, &commit, &with, cancel)
            .map(|(ahead, behind)| Reply::Compared { ahead, behind }),
        Request::Trust { primary, plan } => {
            worktree_creation::trust(&primary, &plan, cancel).map(|()| Reply::Trusted)
        }
        Request::Resolve { mut input, consent } => {
            // The window can't say where this computer keeps its worktrees.
            input.managed_directory = managed_directory();
            Ok(Reply::Resolved(
                worktree_creation::resolve(&input, consent.as_ref(), cancel).map(Box::new),
            ))
        }
        Request::PrepareSetup {
            primary,
            worktree,
            plan,
            operation: _,
        } => worktree_creation::prepare_setup(&primary, &worktree, &plan, cancel)
            .map(|prepared| Reply::SetupPrepared(Box::new(prepared))),
        Request::PreparePullRequest(target) => {
            crate::pull_request_checkout::prepare(&target, cancel)
                .map(|prepared| Reply::PullRequest(Box::new(prepared)))
        }
        Request::ReconcilePullRequest(plan) => {
            worktree_creation::reconcile_pull_request(&plan, cancel)
                .map(|receipt| Reply::Reconciled(Box::new(receipt)))
        }
        Request::Start { .. }
        | Request::Follow { .. }
        | Request::Cancel { .. }
        | Request::Operations { .. } => unreachable!("answered from the journal"),
    }
}

/// Where this computer's own app puts worktrees.
fn managed_directory() -> String {
    crate::instance::settings_path()
        .and_then(|path| crate::settings::load(path).ok())
        .unwrap_or_default()
        .managed_worktree_directory
}
