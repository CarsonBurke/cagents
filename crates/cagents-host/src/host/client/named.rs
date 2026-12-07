//! Named requests are decoded and authorized one operation at a time.

use super::*;
use crate::terminal_ipc::named::{
    AttachCheckedTerminal, AttachCheckedTerminalReply, NamedEnvelope, Operation, RecoverTerminal,
    WorkspaceSequence, WorkspaceSequenceReply,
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
    let capability = frame.capability().filter(|&name| negotiated.contains(name));
    let replay =
        (capability == Some(AttachCheckedTerminal::CAPABILITY)).then(|| delivery.replay_hold());
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        dispatch(host, client_id, stream, &frame, &proof, capability)
    }))
    .unwrap_or_else(|_| {
        Err(ProtocolError::new(
            ProtocolErrorCode::Internal,
            "the daemon failed while handling this request",
            false,
        ))
    });
    match result {
        Ok((reply, extras)) => {
            let reply = super::super::delivery::Outbound::named(reply);
            if let Some(replay) = replay {
                replay.push(reply).is_ok()
                    && extras.into_iter().all(|message| {
                        replay
                            .push(ServerEnvelope {
                                version: PROTOCOL_VERSION,
                                request_id: None,
                                proof: proof.clone(),
                                message,
                            })
                            .is_ok()
                    })
            } else {
                debug_assert!(extras.is_empty());
                delivery.push(reply).is_ok()
            }
        }
        Err(error) => push_error(delivery, host, frame.request_id, error).is_ok(),
    }
}

fn dispatch(
    host: &SharedHost,
    client_id: ClientId,
    stream: &UnixStream,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
    capability: Option<crate::terminal_ipc::capabilities::Capability>,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    use crate::workspace_model::metadata;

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
            let (response, _, _) = process_wire_request(host, client_id, request, Some(stream))
                .map_err(WireFailure::reply)?;
            match response {
                crate::terminal_ipc::PreparedResponse::Decoded(
                    ServerResponse::WorkspaceMetadata(metadata::Reply::Sequence {
                        identity,
                        sequence,
                    }),
                ) => reply::<WorkspaceSequence>(
                    frame,
                    proof,
                    WorkspaceSequenceReply { identity, sequence },
                    Vec::new(),
                ),
                _ => Err(ProtocolError::new(
                    ProtocolErrorCode::Internal,
                    "workspace sequence request returned an unexpected reply",
                    false,
                )),
            }
        }
        Some(RecoverTerminal::CAPABILITY) => {
            let recovery = payload::<RecoverTerminal>(frame)?;
            let recovered = super::terminal_recovery::answer(host, client_id, &recovery, stream)
                .map_err(WireFailure::reply)?;
            reply::<RecoverTerminal>(frame, proof, recovered, Vec::new())
        }
        Some(AttachCheckedTerminal::CAPABILITY) => {
            let attach = payload::<AttachCheckedTerminal>(frame)?;
            let request = ClientRequest::Attach {
                terminal_id: attach.terminal_id,
                after_generation: attach.after_generation,
                after_event_sequence: attach.after_event_sequence,
            };
            let gate = control_gate(host);
            let _shared = gate.shared();
            ensure_request_open(host, &request)?;
            ensure_startup_recovery_request(host, &request)?;
            super::super::agent_execution::terminals::admit(host, client_id, &request)?;
            super::super::account_lifecycle::admit(host, &request)?;
            super::super::worktree_removal::admit(host, &request)?;
            if request_abandoned(stream, true) {
                return Err(WireFailure::Abandoned.reply());
            }
            let (response, extras, _) = attach_terminal_for_replay(
                host,
                client_id,
                attach.terminal_id,
                attach.after_generation,
                attach.after_event_sequence,
                Some(attach.worker),
            )?;
            let ServerResponse::Attached { terminal } = response else {
                unreachable!("checked attachment uses the standard terminal replay")
            };
            reply::<AttachCheckedTerminal>(
                frame,
                proof,
                AttachCheckedTerminalReply {
                    terminal,
                    worker: attach.worker,
                },
                extras,
            )
        }
        _ => Err(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "this connection did not negotiate the requested named operation",
            false,
        )),
    }
}

fn payload<R: Operation>(frame: &NamedEnvelope) -> Result<R, ProtocolError> {
    frame.decode_payload().map_err(|_| {
        ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "invalid named request payload",
            false,
        )
    })
}

fn reply<R: Operation>(
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
    payload: R::Reply,
    extras: Vec<ServerMessage>,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    NamedEnvelope::new(
        frame.version,
        frame.request_id,
        proof.clone(),
        R::CAPABILITY,
        payload,
    )
    .map(|reply| (reply, extras))
    .map_err(|error| ProtocolError::new(ProtocolErrorCode::Internal, error.to_string(), false))
}
