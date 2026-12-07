//! Named requests are decoded and authorized one operation at a time.

use super::*;
use crate::terminal_ipc::named::{
    ChatOpenHistory, ChatOpenHistoryReply, NamedEnvelope, Operation, ReopenObservedProject,
    ReopenObservedProjectReply, WorkspaceSequence, WorkspaceSequenceReply,
};

pub(super) fn serve(
    host: &SharedHost,
    client_id: ClientId,
    stream: &UnixStream,
    delivery: &Arc<DeliveryQueue>,
    frame: NamedEnvelope,
    negotiated: Capabilities,
) -> bool {
    let proof = current_proof(host);
    if let Err(error) = validate_proof(Some(&frame.proof), &proof) {
        let _ = push_error(delivery, host, frame.request_id, error);
        return false;
    }
    if frame.version != PROTOCOL_VERSION {
        let _ = push_error(
            delivery,
            host,
            frame.request_id,
            ProtocolError::new(
                ProtocolErrorCode::UnsupportedVersion,
                format!(
                    "protocol version {} is unsupported; expected {PROTOCOL_VERSION}",
                    frame.version
                ),
                false,
            ),
        );
        return false;
    }
    let _custody_reply = if frame.capability() == Some(ChatOpenHistory::CAPABILITY)
        && negotiated.contains(ChatOpenHistory::CAPABILITY)
    {
        match CustodyReply::new(host, client_id) {
            Ok(reply) => Some(reply),
            Err(error) => return push_error(delivery, host, frame.request_id, error).is_ok(),
        }
    } else {
        None
    };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        dispatch(host, client_id, stream, &frame, proof, negotiated)
    }))
    .unwrap_or_else(|_| {
        Err(ProtocolError::new(
            ProtocolErrorCode::Internal,
            "the daemon failed while handling this request",
            false,
        ))
    });
    match result {
        Ok(reply) => delivery
            .push(super::super::delivery::Outbound::named(reply))
            .is_ok(),
        Err(error) => push_error(delivery, host, frame.request_id, error).is_ok(),
    }
}

fn dispatch(
    host: &SharedHost,
    client_id: ClientId,
    stream: &UnixStream,
    frame: &NamedEnvelope,
    proof: HostSessionProof,
    negotiated: Capabilities,
) -> Result<NamedEnvelope, ProtocolError> {
    use crate::workspace_model::metadata;

    let capability = frame.capability().filter(|&name| negotiated.contains(name));
    match capability {
        Some(WorkspaceSequence::CAPABILITY) => {
            frame.decode_payload::<WorkspaceSequence>().map_err(|_| {
                ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    "invalid workspace sequence request payload",
                    false,
                )
            })?;
            // Use the same startup, shutdown and authority checks as the
            // baseline request on older clients.
            let request = ClientRequest::ReadWorkspaceMetadata {
                query: metadata::Query::Sequence,
            };
            let (reply, _, _) = process_wire_request(host, client_id, request, Some(stream))
                .map_err(WireFailure::reply)?;
            match reply {
                crate::terminal_ipc::PreparedResponse::Decoded(
                    ServerResponse::WorkspaceMetadata(metadata::Reply::Sequence {
                        identity,
                        sequence,
                    }),
                ) => NamedEnvelope::new(
                    frame.version,
                    frame.request_id,
                    proof,
                    WorkspaceSequence::CAPABILITY,
                    WorkspaceSequenceReply { identity, sequence },
                )
                .map_err(|error| {
                    ProtocolError::new(ProtocolErrorCode::Internal, error.to_string(), false)
                }),
                _ => Err(ProtocolError::new(
                    ProtocolErrorCode::Internal,
                    "workspace sequence request returned an unexpected reply",
                    false,
                )),
            }
        }
        Some(ChatOpenHistory::CAPABILITY) => {
            let request = frame.decode_payload::<ChatOpenHistory>().map_err(|_| {
                ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    "invalid saved-history request payload",
                    false,
                )
            })?;
            // Use ordinary chat-start admission to reserve the allocation and
            // check its scope. The request itself can only open a reader.
            let admission = ClientRequest::ChatStart {
                session: request.session.clone(),
                source: None,
                terminate_source: false,
                execution_environment: Default::default(),
            };
            ensure_request_open(host, &admission)?;
            ensure_startup_recovery_request(host, &admission)?;
            let gate = control_gate(host);
            let _shared = gate.shared();
            ensure_request_open(host, &admission)?;
            ensure_startup_recovery_request(host, &admission)?;
            super::super::agent_execution::terminals::admit(host, client_id, &admission)?;
            super::super::account_lifecycle::ensure_idle(host)?;
            super::super::worktree_removal::admit(host, &admission)?;
            let response =
                super::super::chat::open_saved_history(host, client_id, request.session)?;
            let ServerResponse::ChatAttached { session, snapshot } = response else {
                return Err(ProtocolError::new(
                    ProtocolErrorCode::Internal,
                    "saved-history request returned an unexpected reply",
                    false,
                ));
            };
            NamedEnvelope::new(
                frame.version,
                frame.request_id,
                proof,
                ChatOpenHistory::CAPABILITY,
                ChatOpenHistoryReply { session, snapshot },
            )
            .map_err(|error| {
                ProtocolError::new(ProtocolErrorCode::Internal, error.to_string(), false)
            })
        }
        Some(ReopenObservedProject::CAPABILITY) => {
            let request = frame
                .decode_payload::<ReopenObservedProject>()
                .map_err(|_| {
                    ProtocolError::new(
                        ProtocolErrorCode::InvalidRequest,
                        "invalid observed project reopen payload",
                        false,
                    )
                })?;
            let receipt = reopen_observed_project(host, client_id, stream, request)?;
            let reply = ReopenObservedProjectReply::from_receipt(receipt).ok_or_else(|| {
                ProtocolError::new(
                    ProtocolErrorCode::Internal,
                    "project reopen did not return its project row",
                    false,
                )
            })?;
            NamedEnvelope::new(
                frame.version,
                frame.request_id,
                proof,
                ReopenObservedProject::CAPABILITY,
                reply,
            )
            .map_err(|error| {
                ProtocolError::new(ProtocolErrorCode::Internal, error.to_string(), false)
            })
        }
        _ => Err(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "this connection did not negotiate the requested named operation",
            false,
        )),
    }
}

fn reopen_observed_project(
    host: &SharedHost,
    client: ClientId,
    stream: &UnixStream,
    request: ReopenObservedProject,
) -> Result<crate::workspace_model::delta::EditReceipt, ProtocolError> {
    let ReopenObservedProject {
        repository,
        name,
        kind,
        observed,
    } = request;
    let ordinary = ClientRequest::ApplyWorkspaceEdit {
        edit: crate::workspace_model::ModelEdit::ReopenProject {
            repository: repository.clone(),
            name: name.clone(),
            kind,
        },
    };
    let gate = control_gate(host);
    let _shared = gate.shared();
    admission(&ordinary, || {
        ensure_request_open(host, &ordinary)?;
        ensure_startup_recovery_request(host, &ordinary)?;
        super::super::agent_execution::terminals::admit(host, client, &ordinary)?;
        super::super::account_lifecycle::admit(host, &ordinary)?;
        super::super::worktree_removal::admit(host, &ordinary)
    })?;
    if request_abandoned(stream, false) {
        return Err(WireFailure::Abandoned.reply());
    }
    let receipt = super::super::workspace::reopen_observed_project(
        host, client, repository, name, kind, observed,
    )?;
    crate::daemon::wake();
    Ok(receipt)
}
