//! Operations on this device: its files, accounts, providers and trusted peers.

use super::*;
use crate::host::agent_execution::terminals::Act;

/// Performs one operation on this device. What runs long gives up `shared`
/// first, and anything else keeps it until the operation is done.
pub(super) fn operate(
    host: &SharedHost,
    client_id: ClientId,
    shared: Option<Shared<'_>>,
    operation: crate::device_service::Operation,
    stream: Option<&UnixStream>,
) -> Result<RequestOutcome, ProtocolError> {
    use crate::device_service::{GitOperation, Operation};
    match operation {
        Operation::Git {
            root,
            operation: GitOperation::RemoveWorktree { name },
        } => remove_worktree(host, client_id, shared, root, name, false),
        Operation::Git {
            root,
            operation: GitOperation::CloseAndRemoveWorktree { name },
        } => remove_worktree(host, client_id, shared, root, name, true),
        Operation::CloseSessions(scope) => close_sessions(host, client_id, shared, scope),
        Operation::Write { .. } => Err(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "Update the window's cagents installation before saving files on this device.",
            false,
        )),
        Operation::AccountReset { request } => reset_account(host, client_id, request),
        operation => {
            admit(host, &operation)?;
            execute(host, client_id, shared, operation, stream)
        }
    }
}

fn remove_worktree(
    host: &SharedHost,
    client_id: ClientId,
    shared: Option<Shared<'_>>,
    root: std::path::PathBuf,
    name: String,
    close_sessions: bool,
) -> Result<RequestOutcome, ProtocolError> {
    drop(shared);
    let reply =
        project_sessions::remove_worktree(host, client_id, root, &name, close_sessions, None)?;
    Ok((ServerResponse::DeviceOperation { reply }, Vec::new(), false))
}

fn close_sessions(
    host: &SharedHost,
    client_id: ClientId,
    shared: Option<Shared<'_>>,
    scope: crate::device_service::SessionCloseScope,
) -> Result<RequestOutcome, ProtocolError> {
    drop(shared);
    let reply = project_sessions::close(
        host,
        client_id,
        scope,
        crate::instance::local_window_database_paths,
    )?;
    Ok((ServerResponse::DeviceOperation { reply }, Vec::new(), false))
}

fn reset_account(
    host: &SharedHost,
    client_id: ClientId,
    request: crate::account::resets::ConsumeRequest,
) -> Result<RequestOutcome, ProtocolError> {
    let actor = crate::host::agent_execution::terminals::reset_actor(host, client_id)?;
    let outcome = crate::host::agent_execution::account_info::consume(host, request, actor)
        .map_err(|message| ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false))?;
    let value = serde_json::to_value(outcome).map_err(|_| {
        ProtocolError::new(
            ProtocolErrorCode::Internal,
            "The reset result could not be encoded; refresh usage before retrying",
            false,
        )
    })?;
    Ok((
        ServerResponse::DeviceOperation {
            reply: crate::device_service::Reply::AccountReset(value),
        },
        Vec::new(),
        false,
    ))
}

/// Refuses an operation on an account another request is changing.
fn admit(
    host: &SharedHost,
    operation: &crate::device_service::Operation,
) -> Result<(), ProtocolError> {
    match operation {
        crate::device_service::Operation::AccountLifecycle { .. } => {
            return Err(ProtocolError::new(
                ProtocolErrorCode::InvalidRequest,
                "Account operations require daemon admission",
                false,
            ));
        }
        crate::device_service::Operation::Skills { launch } => {
            crate::host::account_lifecycle::ensure_launch(
                host,
                &launch.recipe.working_directory,
                &launch.recipe.environment,
                &Default::default(),
                true,
            )?;
            crate::host::account_lifecycle::ensure_launch(
                host,
                &launch.recipe.working_directory,
                &launch.recipe.environment,
                &crate::account::launch_credential_overrides(&launch.recipe),
                true,
            )?;
        }
        crate::device_service::Operation::AccountsUpdate { registry, .. } => {
            let proposed = serde_json::from_value(registry.clone()).map_err(|error| {
                ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    format!("Invalid account preferences: {error}"),
                    false,
                )
            })?;
            crate::host::account_lifecycle::ensure_update(host, &proposed)?;
        }
        crate::device_service::Operation::AccountLogin { account }
        | crate::device_service::Operation::AccountProbe { account, .. }
        | crate::device_service::Operation::AccountProbeAfterLogin { account } => {
            crate::host::account_lifecycle::ensure_paths(host, account.resolved_home())?;
        }
        _ => {}
    }
    Ok(())
}

fn execute(
    host: &SharedHost,
    client_id: ClientId,
    shared: Option<Shared<'_>>,
    operation: crate::device_service::Operation,
    stream: Option<&UnixStream>,
) -> Result<RequestOutcome, ProtocolError> {
    let reply = match operation {
        crate::device_service::Operation::AccountDefault {
            expected_revision,
            provider,
            selection,
        } => crate::device_service::account_default(expected_revision, provider, &selection)
            .map_err(lifecycle_refusal)?,
        crate::device_service::Operation::AccountsUpdate {
            expected_revision,
            registry,
        } => crate::device_service::update_accounts(expected_revision, registry)
            .map_err(lifecycle_refusal)?,
        crate::device_service::Operation::StageImagePart(part) => {
            crate::device_service::image_upload::receive(client_id, part).map_err(|message| {
                ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
            })?
        }
        crate::device_service::Operation::StageFilePart(part) => {
            crate::device_service::file_upload::receive(client_id, part).map_err(|message| {
                ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
            })?
        }
        // The first part hashes the file and each part streams a chunk,
        // touching nothing of the host's, so it doesn't hold back
        // shutdown or an upgrade.
        crate::device_service::Operation::ReadFilePart(request) => {
            drop(shared);
            crate::device_service::file_download::serve(client_id, request).map_err(|message| {
                ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
            })?
        }
        operation => {
            use crate::device_service::{self, GitOperation, Operation};
            let reply = match operation {
                Operation::AccountsRead | Operation::AccountsRefresh => {
                    device_service::accounts(|| drop(shared))
                }
                Operation::Repository(request) => repository(shared, &request, stream),
                Operation::RepositorySave(part) => {
                    device_service::editor_save::receive(client_id, part, |write| {
                        cagents_source_control::device::execute_request_for_peer(
                            crate::repository::RepositoryRequest::WriteFile(write),
                            stream.map(AsFd::as_fd),
                        )
                    })
                    .map(|reply| reply.unwrap_or(device_service::Reply::RepositorySavePending))
                }
                Operation::ConversationHistory(request) => {
                    conversation_history(host, shared, request)
                }
                // Git can take minutes, which must not hold the fence that
                // shutdown and upgrades take. A running creation refuses
                // those itself, once it is counted.
                operation @ Operation::Git {
                    operation:
                        GitOperation::CreateWorktree { .. }
                        | GitOperation::CreateWorktreeFromBranch { .. }
                        | GitOperation::RecreateWorktree { .. },
                    ..
                } => {
                    let _creating = host.services().worktree_creations().begin();
                    drop(shared);
                    device_service::execute(operation)
                }
                // Both reads may wait for a creation.
                operation @ Operation::Git {
                    operation: GitOperation::Worktrees,
                    ..
                } => {
                    drop(shared);
                    device_service::execute(operation)
                }
                Operation::Git {
                    root,
                    operation: GitOperation::CheckWorktreeRemoval { name },
                } => {
                    drop(shared);
                    check_worktree_removal(root, name)
                }
                operation => device_service::execute(operation),
            };
            reply.map_err(|message| {
                ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
            })?
        }
    };
    Ok((ServerResponse::DeviceOperation { reply }, Vec::new(), false))
}

/// Answers a window from before it could review a deletion: nothing, or why the
/// worktree stays.
fn check_worktree_removal(
    root: std::path::PathBuf,
    name: String,
) -> Result<crate::device_service::Reply, String> {
    use crate::device_service::{GitOperation, Operation, PreparedWorktreeRemoval, Reply};
    let reply = crate::device_service::execute(Operation::Git {
        root: root.clone(),
        operation: GitOperation::CheckWorktreeRemoval { name: name.clone() },
    })?;
    if !matches!(&reply, Reply::Text(refusal) if refusal.is_empty()) {
        return Ok(reply);
    }
    let kept = PreparedWorktreeRemoval::prepare(root, &name).and_then(|removal| {
        crate::host::work::removal::discards::ensure_none_for_older_window(
            removal.checkout().path(),
        )
    });
    Ok(Reply::Text(kept.err().unwrap_or_default()))
}

/// Git and GitHub can take over a minute to answer, and a terminal can't close
/// while the gate is held. A read lets it go. A change keeps it, so that a
/// shutdown or an upgrade doesn't cut it off; so does creating a pull request,
/// which changes only GitHub.
fn repository(
    shared: Option<Shared<'_>>,
    request: &str,
    stream: Option<&UnixStream>,
) -> Result<crate::device_service::Reply, String> {
    use crate::repository::RepositoryRequest;
    let request = cagents_source_control::device::read_request(request)?;
    let changes =
        request.mutates() || matches!(request, RepositoryRequest::CreatePullRequest { .. });
    let _shared = shared.filter(|_| changes);
    cagents_source_control::device::execute_request_for_peer(request, stream.map(AsFd::as_fd))
}
/// A page reads up to hundreds of transcripts, which must not hold back
/// shutdown or an upgrade, so reading lets the gate go. Asking an agent starts
/// it in its account home, so that keeps the gate an account operation waits
/// for, as a probe does.
fn conversation_history(
    host: &SharedHost,
    shared: Option<Shared<'_>>,
    request: String,
) -> Result<crate::device_service::Reply, String> {
    use crate::device_service;
    // A test keeps nothing beside the instance's caches.
    let store = (!cfg!(test))
        .then(cagents_conversation_history::device::store_path)
        .flatten();
    cagents_conversation_history::device::execute(&request, store, |account| {
        let Some(account) = account else {
            return Ok(None);
        };
        crate::host::account_lifecycle::ensure_paths(host, account.resolved_home())
            .map_err(|error| error.message)?;
        Ok(Some(shared))
    })
    .map(device_service::Reply::ConversationHistory)
}

pub(super) fn trust(
    host: &SharedHost,
    client_id: ClientId,
    shared: Option<Shared<'_>>,
    request: crate::device_trust::Request,
) -> Result<RequestOutcome, ProtocolError> {
    drop(shared);
    use crate::device_trust::Request;
    let act = match &request {
        Request::Links => None,
        Request::SaveLink { device, .. } => Some(("link_device", device.clone())),
        Request::SetAgentsAllowed {
            device,
            allowed: true,
        } => Some(("allow_agents_on_device", device.clone())),
        Request::SetAgentsAllowed {
            device,
            allowed: false,
        } => Some(("deny_agents_on_device", device.clone())),
        Request::RemoveLink { device } => Some(("unlink_device", device.clone())),
        Request::RegisterPeer { label, .. } => Some(("register_computer", label.clone())),
        Request::ForgetPeer { peer } => Some(("forget_computer", peer.to_string())),
    }
    .map(|(name, subject)| Act::begin(host, client_id, name, subject));
    let reply = crate::host::device_trust::process(host, request);
    if let Some(act) = act {
        act.end_with(&reply);
    }
    Ok((ServerResponse::DeviceTrust(reply?), Vec::new(), false))
}

pub(super) fn peer_challenge(
    host: &SharedHost,
    client_id: ClientId,
) -> Result<RequestOutcome, ProtocolError> {
    let nonce = crate::host::device_trust::challenge(host, client_id)?;
    Ok((ServerResponse::PeerChallenge { nonce }, Vec::new(), false))
}

pub(super) fn peer_authenticate(
    host: &SharedHost,
    client_id: ClientId,
    shared: Option<Shared<'_>>,
    peer: uuid::Uuid,
    claim: crate::device_trust::Claim,
    proof: [u8; crate::device_trust::SECRET_BYTES],
) -> Result<RequestOutcome, ProtocolError> {
    drop(shared);
    let authority = crate::host::device_trust::authenticate(host, client_id, peer, &claim, &proof)?;
    Ok((
        ServerResponse::PeerAuthenticated { authority },
        Vec::new(),
        false,
    ))
}

pub(super) fn sign_challenge(
    host: &SharedHost,
    shared: Option<Shared<'_>>,
    authority: crate::agent_execution::Authority,
    device: String,
    nonce: [u8; crate::device_trust::SECRET_BYTES],
) -> Result<RequestOutcome, ProtocolError> {
    drop(shared);
    let (peer, claim, proof) = crate::host::device_trust::sign(host, &authority, &device, &nonce)?;
    Ok((
        ServerResponse::DeviceProof { peer, claim, proof },
        Vec::new(),
        false,
    ))
}

pub(super) fn provider_status(shared: Option<Shared<'_>>) -> Result<RequestOutcome, ProtocolError> {
    drop(shared);
    let providers = crate::host::provider_status::snapshot()?;
    Ok((ServerResponse::ProviderStatus(providers), Vec::new(), false))
}

pub(super) fn provider_update(
    host: &SharedHost,
    shared: Option<Shared<'_>>,
    provider: crate::agent::Provider,
) -> Result<RequestOutcome, ProtocolError> {
    drop(shared);
    let providers = crate::host::provider_update::request(
        host,
        provider,
        crate::host::provider_update::Operation::Update,
    )?;
    Ok((ServerResponse::ProviderStatus(providers), Vec::new(), false))
}

pub(super) fn provider_manage(
    host: &SharedHost,
    shared: Option<Shared<'_>>,
    provider: crate::agent::Provider,
) -> Result<RequestOutcome, ProtocolError> {
    drop(shared);
    let providers = crate::host::provider_update::request(
        host,
        provider,
        crate::host::provider_update::Operation::Manage,
    )?;
    Ok((ServerResponse::ProviderStatus(providers), Vec::new(), false))
}

pub(super) fn watch_stats(
    host: &SharedHost,
    client_id: ClientId,
    shared: Option<Shared<'_>>,
) -> Result<RequestOutcome, ProtocolError> {
    drop(shared);
    let delivery = host
        .watchers()
        .delivery(client_id)
        .map(|delivery| Arc::downgrade(&delivery));
    let unavailable =
        |message: &str| ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false);
    let delivery = delivery.ok_or_else(|| unavailable("This connection cannot be sent updates"))?;
    let (revision, stats) = host
        .device_stats()
        .watch(client_id, delivery, host.proof_arc())
        .map_err(|message| unavailable(&message))?;
    Ok((
        ServerResponse::DeviceStats { revision, stats },
        Vec::new(),
        false,
    ))
}
