//! Named requests are decoded and authorized one operation at a time.

use super::*;
use crate::terminal_ipc::named::{
    AttachCheckedTerminal, AttachCheckedTerminalReply, ChatOpenHistory, ChatOpenHistoryReply,
    NamedEnvelope, Operation, PrepareTerminalTranscript, RecoverTerminal, ReopenObservedProject,
    ReopenObservedProjectReply, WorkspaceSequence, WorkspaceSequenceReply,
};

/// One exact reservation may ask this connection’s daemon to choose its path.
pub(super) struct PendingTranscript {
    pane: crate::model::CardId,
    terminal: crate::model::TerminalId,
    path: std::path::PathBuf,
}

impl PendingTranscript {
    pub(super) fn for_request(&self, request: &ClientRequest) -> Option<&std::path::Path> {
        match request {
            ClientRequest::CompletePendingTerminal {
                pane, terminal_id, ..
            } if *pane == self.pane && *terminal_id == self.terminal => Some(&self.path),
            _ => None,
        }
    }
}

pub(super) fn serve(
    host: &SharedHost,
    client_id: ClientId,
    stream: &UnixStream,
    delivery: &Arc<DeliveryQueue>,
    frame: NamedEnvelope,
    negotiated: Capabilities,
    pending_transcript: &mut Option<PendingTranscript>,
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
    let _custody_reply = if capability == Some(ChatOpenHistory::CAPABILITY) {
        match CustodyReply::new(host, client_id) {
            Ok(reply) => Some(reply),
            Err(error) => return push_error(delivery, host, frame.request_id, error).is_ok(),
        }
    } else {
        None
    };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        dispatch(
            host,
            client_id,
            stream,
            &frame,
            &proof,
            capability,
            pending_transcript,
        )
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
    pending_transcript: &mut Option<PendingTranscript>,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    use crate::{device_service, workspace_model::metadata};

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
            let (response, _, _) =
                process_wire_request(host, client_id, request, Some(stream), None)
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
            reply::<ChatOpenHistory>(
                frame,
                proof,
                ChatOpenHistoryReply { session, snapshot },
                Vec::new(),
            )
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
            let opened = ReopenObservedProjectReply::from_receipt(receipt).ok_or_else(|| {
                ProtocolError::new(
                    ProtocolErrorCode::Internal,
                    "project reopen did not return its project row",
                    false,
                )
            })?;
            reply::<ReopenObservedProject>(frame, proof, opened, Vec::new())
        }
        Some(device_service::editor::Request::CAPABILITY) => {
            use device_service::editor::Request;
            let request = frame.decode_payload::<Request>().map_err(|_| {
                ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    "invalid Device editor request",
                    false,
                )
            })?;
            let (root, path) = match &request {
                Request::Read { root, path } | Request::Write { root, path, .. } => (root, path),
            };
            // Both editor operations use the baseline Device file admission.
            // The versioned operation itself runs only under that admission.
            let baseline = ClientRequest::DeviceOperation {
                operation: device_service::Operation::Read {
                    root: root.clone(),
                    path: path.clone(),
                },
            };
            ensure_request_open(host, &baseline)?;
            ensure_startup_recovery_request(host, &baseline)?;
            let gate = control_gate(host);
            let _shared = gate.shared();
            ensure_request_open(host, &baseline)?;
            ensure_startup_recovery_request(host, &baseline)?;
            super::super::agent_execution::terminals::admit(host, client_id, &baseline)?;
            super::super::account_lifecycle::admit(host, &baseline)?;
            super::super::worktree_removal::admit(host, &baseline)?;
            let saved = device_service::editor::execute(request).map_err(|error| {
                ProtocolError::new(ProtocolErrorCode::InvalidRequest, error, false)
            })?;
            reply::<Request>(frame, proof, saved, Vec::new())
        }
        Some(PrepareTerminalTranscript::CAPABILITY) => {
            let request = frame
                .decode_payload::<PrepareTerminalTranscript>()
                .map_err(|_| {
                    ProtocolError::new(
                        ProtocolErrorCode::InvalidRequest,
                        "invalid terminal transcript request payload",
                        false,
                    )
                })?;
            let gate = control_gate(host);
            let _shared = gate.shared();
            let home = ClientRequest::DeviceOperation {
                operation: crate::device_service::Operation::Home,
            };
            ensure_request_open(host, &home)?;
            ensure_startup_recovery_request(host, &home)?;
            super::super::agent_execution::terminals::admit(host, client_id, &home)?;
            let path = crate::terminal::transcript_path(request.terminal)
                .filter(|path| path.is_absolute());
            if let Some(pane) = request.pending_pane {
                *pending_transcript = path.clone().map(|path| PendingTranscript {
                    pane,
                    terminal: request.terminal,
                    path,
                });
            }
            reply::<PrepareTerminalTranscript>(frame, proof, path, Vec::new())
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
