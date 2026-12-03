//! Select a daemon wire version before starting a multiplexed session.

use std::{
    io::{self, Read},
    os::unix::net::UnixStream,
    time::Instant,
};

use thiserror::Error;

use crate::model::HostSessionProof;

use super::super::{
    ClientEnvelope, ClientRequest, FrameCodec, FrameError, ProtocolError, ProtocolErrorCode,
    ServerEnvelope, ServerMessage, ServerResponse,
    client_session::{DeadlineReader, DeadlineWriter, validate_reply},
    decoding_from, read_frame_length, validate_frame_length,
};

// Probes offer no resume cursors. Even a refusal must fit in this budget.
const MAX_CONNECT_FRAME_BYTES: usize = 64 * 1024;
const CONNECT_REQUEST_ID: u64 = 1;

#[derive(Debug)]
pub struct Connected {
    pub stream: UnixStream,
    pub protocol: u16,
    pub proof: HostSessionProof,
    pub next_request_id: u64,
}

#[derive(Debug, Error)]
pub enum ConnectError {
    #[error("invalid daemon protocol offer {offered} with fallback {legacy}")]
    InvalidVersions { offered: u16, legacy: u16 },
    #[error("version selection requires a complete daemon proof")]
    IncompletePin,
    #[error("daemon connection deadline elapsed")]
    Deadline,
    #[error("could not open a daemon connection: {0}")]
    Dial(#[source] io::Error),
    #[error("could not configure the daemon connection: {0}")]
    Configure(#[source] io::Error),
    #[error(transparent)]
    Frame(#[from] FrameError),
    #[error("the daemon closed the connection before answering Connect")]
    Closed,
    #[error("invalid daemon Connect reply")]
    InvalidReply,
    #[error("daemon Connect reply came from a different daemon")]
    ProofMismatch,
    #[error("Connect expected daemon protocol {expected} and received {actual}")]
    Version { expected: u16, actual: u16 },
    #[error("daemon refused Connect ({:?}): {}", .0.code, .0.message)]
    Refused(ProtocolError),
}

/// Offer a protocol using the ordinary Connect frame. The caller supplies a
/// known older version whose Connect, proof and version-refusal reply can be
/// read by the offered protocol. The dialer uses the same endpoint and
/// credentials for both attempts, which share the original deadline.
///
/// The returned stream has completed Connect and cleared its handshake
/// timeouts. The caller still authenticates the connection and exchanges the
/// multiplexing acknowledgement before it starts sending multiplexed frames.
pub fn connect(
    offered: u16,
    legacy: u16,
    expected_host: &HostSessionProof,
    deadline: Instant,
    mut dial: impl FnMut(Instant) -> io::Result<UnixStream>,
) -> Result<Connected, ConnectError> {
    if legacy == 0 || offered <= legacy {
        return Err(ConnectError::InvalidVersions { offered, legacy });
    }
    if !expected_host.is_complete() {
        return Err(ConnectError::IncompletePin);
    }

    let (stream, reply) = exchange(offered, expected_host, deadline, &mut dial)?;
    if reply.version == legacy
        && matches!(
            &reply.message,
            ServerMessage::Error(ProtocolError {
                code: ProtocolErrorCode::UnsupportedVersion,
                retryable: false,
                ..
            })
        )
    {
        drop(stream);
        let (stream, reply) = exchange(legacy, expected_host, deadline, &mut dial)?;
        return finish_connect(stream, reply, legacy);
    }

    finish_connect(stream, reply, offered)
}

fn exchange(
    protocol: u16,
    expected_host: &HostSessionProof,
    deadline: Instant,
    dial: &mut impl FnMut(Instant) -> io::Result<UnixStream>,
) -> Result<(UnixStream, ServerEnvelope), ConnectError> {
    if Instant::now() >= deadline {
        return Err(ConnectError::Deadline);
    }
    let mut stream = dial(deadline).map_err(ConnectError::Dial)?;
    FrameCodec::new(MAX_CONNECT_FRAME_BYTES).write(
        &mut DeadlineWriter::new(&mut stream, deadline),
        &ClientEnvelope {
            version: protocol,
            request_id: CONNECT_REQUEST_ID,
            proof: None,
            request: ClientRequest::Connect {
                expected_host: Some(expected_host.clone()),
                resume: Vec::new(),
            },
        },
    )?;
    let reply = read_reply(protocol, &mut DeadlineReader::new(&mut stream, deadline))?;

    // The envelope may deliberately be in the legacy version. Check id and
    // both proofs before treating its version number as meaningful.
    validate_reply(&reply, reply.version, CONNECT_REQUEST_ID)
        .map_err(|_| ConnectError::InvalidReply)?;
    if &reply.proof != expected_host {
        return Err(ConnectError::ProofMismatch);
    }
    Ok((stream, reply))
}

fn read_reply(protocol: u16, reader: &mut impl Read) -> Result<ServerEnvelope, ConnectError> {
    let length = read_frame_length(reader)?.ok_or(ConnectError::Closed)?;
    validate_frame_length(length, MAX_CONNECT_FRAME_BYTES)?;
    let mut payload = Vec::new();
    payload
        .try_reserve_exact(length)
        .map_err(|_| FrameError::Allocation { requested: length })?;
    payload.resize(length, 0);
    reader.read_exact(&mut payload).map_err(FrameError::from)?;
    let (reply, suffix) = decoding_from(protocol, || postcard::take_from_bytes(&payload))
        .map_err(FrameError::from)?;
    if !suffix.is_empty() {
        return Err(ConnectError::InvalidReply);
    }
    Ok(reply)
}

fn finish_connect(
    stream: UnixStream,
    reply: ServerEnvelope,
    expected: u16,
) -> Result<Connected, ConnectError> {
    if reply.version != expected {
        return Err(ConnectError::Version {
            expected,
            actual: reply.version,
        });
    }
    match reply.message {
        ServerMessage::Response {
            response: ServerResponse::Connected { proof, resumed },
        } if resumed.is_empty() => {
            stream
                .set_read_timeout(None)
                .map_err(ConnectError::Configure)?;
            stream
                .set_write_timeout(None)
                .map_err(ConnectError::Configure)?;
            Ok(Connected {
                stream,
                protocol: expected,
                proof,
                next_request_id: CONNECT_REQUEST_ID + 1,
            })
        }
        ServerMessage::Error(error) => Err(ConnectError::Refused(error)),
        _ => Err(ConnectError::InvalidReply),
    }
}

#[cfg(test)]
mod tests;
