use std::{io::Read, time::Instant};

use crate::terminal_ipc::{
    ProtocolErrorCode, ServerMessage,
    client_session::{DeadlineReader, DeadlineWriter},
    named::{
        Frame, NamedEnvelope, Operation, RecoverTerminal, TerminalRecoveryAttachment, read_response,
    },
    write_frame,
};

use super::{ControlClient, ControlError, Signer, message_name, reply_error, sign_here};

impl ControlClient {
    pub fn recover_terminal_on_device(
        &mut self,
        recovery: RecoverTerminal,
    ) -> Result<Option<Box<TerminalRecoveryAttachment>>, ControlError> {
        let reply = self.request_named_until(
            recovery,
            sign_here,
            Some(Instant::now() + super::TERMINAL_SPAWN_REPLY_TIMEOUT),
        );
        self.restore_request_timeouts(reply)?
            .ok_or_else(|| ControlError::Remote {
                code: ProtocolErrorCode::InvalidRequest,
                message: "Update cagents on the selected device to recover this saved terminal"
                    .into(),
                retryable: false,
            })
    }

    pub(super) fn request_named<R: Operation>(
        &mut self,
        request: R,
    ) -> Result<Option<R::Reply>, ControlError> {
        self.request_named_with(request, sign_here)
    }

    pub(super) fn request_named_with<R: Operation>(
        &mut self,
        request: R,
        sign: Signer,
    ) -> Result<Option<R::Reply>, ControlError> {
        self.request_named_until(request, sign, None)
    }

    fn request_named_until<R: Operation>(
        &mut self,
        request: R,
        sign: Signer,
        deadline: Option<Instant>,
    ) -> Result<Option<R::Reply>, ControlError> {
        let capability = R::CAPABILITY;
        if !self.supports(capability) {
            return Ok(None);
        }
        self.renew_device_peer(sign, deadline)?;
        let request_id = self.take_request_id();
        let request = NamedEnvelope::new(
            self.protocol,
            request_id,
            self.proof.clone(),
            capability,
            request,
        )?;
        let timeout = deadline
            .map(|deadline| deadline.saturating_duration_since(Instant::now()))
            .or_else(|| self.stream.read_timeout().ok().flatten());
        if let Some(deadline) = deadline {
            let write_deadline = deadline.min(Instant::now() + super::io_timeout());
            write_frame(
                &mut DeadlineWriter::new(&mut self.stream, write_deadline),
                &request.wire(),
            )?;
        } else {
            write_frame(&mut self.stream, &request.wire())?;
        }
        loop {
            let mut deadline_reader;
            let stream: &mut dyn Read = match deadline {
                Some(deadline) => {
                    deadline_reader = DeadlineReader::new(&mut self.stream, deadline);
                    &mut deadline_reader
                }
                None => &mut self.stream,
            };
            let mut reader = stream.take(u64::MAX);
            let frame = read_response(&mut reader)
                .map_err(|error| reply_error(error, timeout))?
                .ok_or(ControlError::ConnectionClosed)?;
            let frame_bytes = (u64::MAX - reader.limit()) as usize;

            let actual = match &frame {
                Frame::Named(reply) => {
                    self.validate_pinned_peer(reply.version, &reply.proof)?;
                    Some(reply.request_id)
                }
                Frame::Baseline(envelope) => {
                    self.validate_pinned_envelope(envelope)?;
                    envelope.request_id
                }
            };
            if let Some(actual) = actual
                && actual != request_id
            {
                return Err(ControlError::RequestIdMismatch {
                    expected: request_id,
                    actual: Some(actual),
                });
            }

            match frame {
                Frame::Named(reply) if reply.capability() == Some(capability) => {
                    return Ok(Some(reply.decode_payload()?));
                }
                Frame::Named(_) => {
                    return Err(ControlError::UnexpectedMessage {
                        expected: "the requested named reply",
                        actual: "a different named reply",
                    });
                }
                Frame::Baseline(envelope) if actual.is_none() => {
                    self.absorb_for_reply(envelope.message, frame_bytes, None)?;
                }
                Frame::Baseline(envelope) => match envelope.message {
                    ServerMessage::Error(error) => {
                        return Err(ControlError::Remote {
                            code: error.code,
                            message: error.message,
                            retryable: error.retryable,
                        });
                    }
                    message => {
                        return Err(ControlError::UnexpectedMessage {
                            expected: "the requested named reply",
                            actual: message_name(&message),
                        });
                    }
                },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::HostSessionProof,
        terminal_ipc::{
            ClientEnvelope, ClientRequest, FrameCodec, MAX_FRAME_BYTES, PROTOCOL_VERSION,
            ServerEnvelope, ServerResponse,
            capabilities::Capabilities,
            named::{WorkspaceSequence, WorkspaceSequenceReply},
            read_frame,
        },
        workspace_model::metadata,
    };
    use std::{os::unix::net::UnixStream, thread};

    #[test]
    fn workspace_sequence_falls_back_to_the_baseline_daemon() {
        let (client, mut daemon) = UnixStream::pair().unwrap();
        let peer = thread::spawn(move || {
            let proof = HostSessionProof {
                host_session_id: "session".into(),
                boot_id: "boot".into(),
                host_incarnation: "incarnation".into(),
            };
            let connect: ClientEnvelope = read_frame(&mut daemon).unwrap().unwrap();
            let welcome = ServerEnvelope {
                version: connect.version,
                request_id: Some(connect.request_id),
                proof: proof.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: proof.clone(),
                        resumed: Vec::new(),
                    },
                },
            };
            write_frame(&mut daemon, &welcome).unwrap();

            let query: ClientEnvelope = read_frame(&mut daemon).unwrap().unwrap();
            assert_eq!(query.proof, Some(proof.clone()));
            assert!(matches!(
                query.request,
                ClientRequest::ReadWorkspaceMetadata {
                    query: metadata::Query::Sequence
                }
            ));
            let response = ServerEnvelope {
                request_id: Some(query.request_id),
                message: ServerMessage::Response {
                    response: ServerResponse::WorkspaceMetadata(metadata::Reply::Sequence {
                        identity: uuid::Uuid::nil(),
                        sequence: 12,
                    }),
                },
                ..welcome
            };
            write_frame(&mut daemon, &response).unwrap();
        });
        let mut client = ControlClient::from_stream(client).unwrap();
        assert_eq!(
            client.read_workspace_sequence().unwrap(),
            Some((uuid::Uuid::nil(), 12))
        );
        peer.join().unwrap();
    }

    #[test]
    fn a_named_reply_still_requires_the_pinned_daemon_proof() {
        let (client, mut daemon) = UnixStream::pair().unwrap();
        let peer = thread::spawn(move || {
            let proof = HostSessionProof {
                host_session_id: "session".into(),
                boot_id: "boot".into(),
                host_incarnation: "incarnation".into(),
            };
            let connect: ClientEnvelope = read_frame(&mut daemon).unwrap().unwrap();
            let welcome = ServerEnvelope {
                version: connect.version,
                request_id: Some(connect.request_id),
                proof: proof.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: proof.clone(),
                        resumed: Vec::new(),
                    },
                },
            };
            write_frame(&mut daemon, &Capabilities::supported().with_frame(welcome)).unwrap();

            let Frame::Named(request) = FrameCodec::new(MAX_FRAME_BYTES)
                .read_decoding(&mut daemon, Frame::<ClientEnvelope>::decode)
                .unwrap()
                .unwrap()
            else {
                panic!("expected a named request");
            };
            let answer = NamedEnvelope::new(
                PROTOCOL_VERSION,
                request.request_id,
                HostSessionProof {
                    host_incarnation: "replacement".into(),
                    ..proof
                },
                WorkspaceSequence::CAPABILITY,
                WorkspaceSequenceReply {
                    identity: uuid::Uuid::nil(),
                    sequence: 12,
                },
            )
            .unwrap();
            write_frame(&mut daemon, &answer.wire()).unwrap();
        });
        let mut client = ControlClient::from_stream(client).unwrap();
        assert!(matches!(
            client.read_workspace_sequence(),
            Err(ControlError::ProofMismatch)
        ));
        peer.join().unwrap();
    }
}
