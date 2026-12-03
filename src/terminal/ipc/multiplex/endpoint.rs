//! Opt-in proof of an ordinary daemon connection switching to mux in place.
//!
//! The endpoint uses a private marker on the existing Authenticate exchange.
//! A legacy parser can read the ordinary request. The client switches only
//! after a correlated, proof-bound acceptance that names a reserved layout.
//! No mux bytes are sent to a peer that returns an ordinary acceptance.
//!
//! Production wiring still needs the daemon's operation authorization for
//! each dispatch and its ordinary legacy handler. A device connection must
//! finish its peer challenge on the same physical client before cutover.
//! The client can offer the full layout or just its control lanes. The server
//! reserves an offered layout after authorization and sends the selection before
//! starting mux. A client offering both layouts already holds every grant the
//! selection can require. Dynamic lanes would need a separate acknowledgement.

use std::{
    collections::BTreeMap,
    io::{self, Read, Write},
    os::unix::net::UnixStream,
    time::Instant,
};

use serde::{Serialize, de::DeserializeOwned};
use thiserror::Error;

use crate::{agent_execution::Authority, model::HostSessionProof};

#[cfg(feature = "host")]
use crate::daemon::{PeerCredentials, peer_credentials, peer_requires_session_authority};

use super::super::{
    ClientEnvelope, ClientRequest, FrameError, LENGTH_PREFIX_BYTES, ProtocolError, ServerEnvelope,
    ServerMessage, ServerResponse,
    client_session::{DeadlineReader, DeadlineWriter, validate_reply},
    decoding_from, encode_frame, encoding_for, read_frame_length, validate_frame_length,
};
#[cfg(feature = "host")]
use super::super::{MAX_CLIENT_FRAME_BYTES, ProtocolErrorCode};
use super::{
    Flow, FlowError, ReceiveBudget, StreamId, Traffic,
    carrier::{BufferBudget, Carrier, CarrierError},
    driver::{Driver, Lane},
    negotiation::{self, ConnectError, Connected},
};

// The original marker still selects the exact full layout. Flexible offers
// use a distinct marker and can only receive one of the two exact selections.
const FULL_MARKER: &[u8] = b"cagents-mux/1";
const CONTROL_MARKER: &[u8] = b"cagents-mux/1/control-only";
const FLEXIBLE_MARKER: &[u8] = b"cagents-mux/1/full-or-control";
const MAX_AUTH_FRAME_BYTES: usize = 64 * 1024;

pub const CONTROL: StreamId = StreamId::new(1).unwrap();
pub const BULK: StreamId = StreamId::new(2).unwrap();
pub const UPDATES: StreamId = StreamId::new(3).unwrap();
const FULL_LANES: [(StreamId, Traffic); 3] = [
    (CONTROL, Traffic::Control),
    (BULK, Traffic::Bulk),
    (UPDATES, Traffic::Control),
];
const CONTROL_LANES: [(StreamId, Traffic); 2] =
    [(CONTROL, Traffic::Control), (UPDATES, Traffic::Control)];

#[derive(Clone, Copy, PartialEq, Eq)]
enum LanePlan {
    Full,
    ControlOnly,
}

impl LanePlan {
    fn lanes(self) -> &'static [(StreamId, Traffic)] {
        match self {
            Self::Full => &FULL_LANES,
            Self::ControlOnly => &CONTROL_LANES,
        }
    }

    #[cfg(feature = "host")]
    fn marker(self) -> &'static [u8] {
        match self {
            Self::Full => FULL_MARKER,
            Self::ControlOnly => CONTROL_MARKER,
        }
    }
}

#[derive(Debug, Error)]
pub enum EndpointError {
    #[error(transparent)]
    Connect(#[from] ConnectError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Frame(#[from] FrameError),
    #[error(transparent)]
    Flow(#[from] FlowError),
    #[error(transparent)]
    Carrier(#[from] CarrierError),
    #[error("invalid multiplex endpoint configuration")]
    Configuration,
    #[error("the socket closed during multiplex admission")]
    Closed,
    #[error("unexpected daemon envelope during multiplex admission")]
    InvalidEnvelope,
    #[error("the peer did not confirm the multiplex capability")]
    Capability,
    #[error("daemon refused multiplex admission ({:?}): {}", .0.code, .0.message)]
    Refused(ProtocolError),
}

pub enum ClientEndpoint {
    /// The legacy daemon has accepted the supplied authority on this socket.
    Legacy(Connected),
    Mux(AdmittedSocket),
}

#[cfg(feature = "host")]
pub enum ServerEndpoint<C> {
    Legacy(LegacySocket),
    Mux(AdmittedSocket<C>),
}

/// The first envelope has been parsed exactly once. The ordinary daemon
/// loop can continue from it using this same physical peer.
#[cfg(feature = "host")]
pub struct LegacySocket {
    pub stream: UnixStream,
    pub first: ClientEnvelope,
    pub peer: PeerAdmission,
}

/// The socket identity and session-authority requirement captured during
/// Connect, before the peer can change its process lineage.
#[cfg(feature = "host")]
pub struct PeerAdmission {
    pub credentials: PeerCredentials,
    pub requires_session_authority: bool,
}

pub struct AdmittedSocket<C = ()> {
    stream: UnixStream,
    protocol: u16,
    proof: HostSessionProof,
    flow: Flow,
    scope: C,
}

pub struct Session<C = ()> {
    pub driver: Driver,
    pub carrier: Carrier,
    pub lanes: BTreeMap<StreamId, Lane>,
    pub scope: C,
}

impl<C> AdmittedSocket<C> {
    /// Transfer this socket to the currently entered Tokio I/O runtime.
    pub fn into_session(self, buffer_budget: BufferBudget) -> Result<Session<C>, EndpointError> {
        self.stream.set_read_timeout(None)?;
        self.stream.set_write_timeout(None)?;
        self.stream.set_nonblocking(true)?;
        let stream = tokio::net::UnixStream::from_std(self.stream)?;
        let (driver, lanes) = Driver::from_admitted_flow(stream, self.flow);
        let carrier = Carrier::bind(&lanes[&CONTROL], self.protocol, self.proof, buffer_budget)?;
        Ok(Session {
            driver,
            carrier,
            lanes,
            scope: self.scope,
        })
    }
}

pub fn connect(
    offered: u16,
    legacy: u16,
    proof: &HostSessionProof,
    authority: Authority,
    receive_budget: ReceiveBudget,
    deadline: Instant,
    dial: impl FnMut(Instant) -> io::Result<UnixStream>,
) -> Result<ClientEndpoint, EndpointError> {
    let selected = negotiation::connect(offered, legacy, proof, deadline, dial)?;
    let reserved = (selected.protocol != legacy)
        .then(|| prepare_preferred_flow(receive_budget))
        .transpose()?;
    let trailer = match &reserved {
        Some((LanePlan::Full, _)) => FLEXIBLE_MARKER,
        Some((LanePlan::ControlOnly, _)) => CONTROL_MARKER,
        None => &[],
    };
    let Connected {
        mut stream,
        protocol,
        proof,
        next_request_id,
    } = selected;
    send(
        &mut stream,
        deadline,
        protocol,
        MAX_AUTH_FRAME_BYTES,
        &ClientEnvelope {
            version: protocol,
            request_id: next_request_id,
            proof: Some(proof.clone()),
            request: ClientRequest::Authenticate { authority },
        },
        trailer,
    )?;
    let (reply, suffix): (ServerEnvelope, _) =
        receive(&mut stream, deadline, protocol, MAX_AUTH_FRAME_BYTES)?;
    validate_reply(&reply, protocol, next_request_id)
        .map_err(|_| EndpointError::InvalidEnvelope)?;
    if reply.proof != proof {
        return Err(EndpointError::InvalidEnvelope);
    }
    match (reply.message, suffix, reserved) {
        (
            ServerMessage::Response {
                response: ServerResponse::Accepted,
            },
            Suffix::Exact(selected),
            Some((offered, mut flow)),
        ) => {
            match (offered, selected) {
                (LanePlan::ControlOnly, LanePlan::Full) => return Err(EndpointError::Capability),
                // These lanes are still private. Release the grant without
                // sending a Cancel for a lane the peer never admitted.
                (LanePlan::Full, LanePlan::ControlOnly) => flow.retire(BULK),
                _ => {}
            }
            Ok(ClientEndpoint::Mux(AdmittedSocket {
                stream,
                protocol,
                proof,
                flow,
                scope: (),
            }))
        }
        (
            ServerMessage::Response {
                response: ServerResponse::Accepted,
            },
            Suffix::Ordinary,
            None,
        ) => {
            stream.set_read_timeout(None)?;
            stream.set_write_timeout(None)?;
            Ok(ClientEndpoint::Legacy(Connected {
                stream,
                protocol,
                proof,
                next_request_id: next_request_id + 1,
            }))
        }
        (
            ServerMessage::Response {
                response: ServerResponse::Accepted,
            },
            _,
            _,
        ) => Err(EndpointError::Capability),
        (ServerMessage::Error(error), Suffix::Ordinary, _) => Err(EndpointError::Refused(error)),
        _ => Err(EndpointError::InvalidEnvelope),
    }
}

/// `offered` is enabled only for an opt-in server. The legacy mode provides
/// the existing version refusal and leaves the matching connection with
/// the ordinary handler. `authorize` receives the physical peer credentials
/// and returns the scope to use for subsequent mux dispatch. That scope
/// should own any registration made before admission finishes.
#[cfg(feature = "host")]
pub fn accept<C>(
    mut stream: UnixStream,
    offered: Option<u16>,
    legacy: u16,
    proof: &HostSessionProof,
    receive_budget: ReceiveBudget,
    deadline: Instant,
    authorize: impl FnOnce(PeerAdmission, Authority, Instant) -> Result<C, ProtocolError>,
) -> Result<ServerEndpoint<C>, EndpointError> {
    if legacy == 0 || offered.is_some_and(|version| version <= legacy) || !proof.is_complete() {
        return Err(EndpointError::Configuration);
    }
    let protocol = offered.unwrap_or(legacy);
    let (first, suffix): (ClientEnvelope, _) =
        receive(&mut stream, deadline, protocol, MAX_CLIENT_FRAME_BYTES)?;
    if suffix != Suffix::Ordinary {
        return Err(EndpointError::InvalidEnvelope);
    }
    if first.version != legacy && Some(first.version) != offered {
        let error = ProtocolError::new(
            ProtocolErrorCode::UnsupportedVersion,
            format!(
                "protocol version {} is unsupported; expected {protocol}",
                first.version
            ),
            false,
        );
        send_reply(
            &mut stream,
            deadline,
            protocol,
            proof,
            first.request_id,
            ServerMessage::Error(error.clone()),
            &[],
        )?;
        return Err(EndpointError::Refused(error));
    }

    let credentials = peer_credentials(&stream)?;
    let peer = PeerAdmission {
        requires_session_authority: peer_requires_session_authority(&stream, credentials),
        credentials,
    };
    if first.version == legacy {
        stream.set_read_timeout(None)?;
        return Ok(ServerEndpoint::Legacy(LegacySocket {
            stream,
            first,
            peer,
        }));
    }

    let auth_id = first
        .request_id
        .checked_add(1)
        .filter(|_| first.request_id != 0)
        .ok_or(EndpointError::InvalidEnvelope)?;
    if first.proof.is_some()
        || !matches!(
            first.request,
            ClientRequest::Connect { expected_host: Some(expected), resume }
                if &expected == proof && resume.is_empty()
        )
    {
        return Err(EndpointError::InvalidEnvelope);
    }
    send_reply(
        &mut stream,
        deadline,
        protocol,
        proof,
        first.request_id,
        ServerMessage::Response {
            response: ServerResponse::Connected {
                proof: proof.clone(),
                resumed: Vec::new(),
            },
        },
        &[],
    )?;

    let (auth, suffix): (ClientEnvelope, _) =
        receive(&mut stream, deadline, protocol, MAX_AUTH_FRAME_BYTES)?;
    if auth.version != protocol || auth.proof.as_ref() != Some(proof) || auth.request_id != auth_id
    {
        return Err(EndpointError::InvalidEnvelope);
    }
    let ClientRequest::Authenticate { authority } = auth.request else {
        return Err(EndpointError::InvalidEnvelope);
    };
    let exact_plan = match suffix {
        Suffix::Exact(plan) => Some(plan),
        Suffix::Flexible => None,
        _ => return Err(EndpointError::Capability),
    };
    let scope = match authorize(peer, authority, deadline) {
        Ok(scope) => scope,
        Err(error) => {
            send_reply(
                &mut stream,
                deadline,
                protocol,
                proof,
                auth_id,
                ServerMessage::Error(error.clone()),
                &[],
            )?;
            return Err(EndpointError::Refused(error));
        }
    };
    let reservation = match exact_plan {
        Some(plan) => prepare_flow(receive_budget, plan).map(|flow| (plan, flow)),
        None => prepare_preferred_flow(receive_budget),
    };
    let (selected, flow) = match reservation {
        Ok(reservation) => reservation,
        Err(error) => {
            send_reply(
                &mut stream,
                deadline,
                protocol,
                proof,
                auth_id,
                ServerMessage::Error(ProtocolError::new(
                    ProtocolErrorCode::QueueFull,
                    error.to_string(),
                    true,
                )),
                &[],
            )?;
            return Err(error.into());
        }
    };
    send_reply(
        &mut stream,
        deadline,
        protocol,
        proof,
        auth_id,
        ServerMessage::Response {
            response: ServerResponse::Accepted,
        },
        selected.marker(),
    )?;
    Ok(ServerEndpoint::Mux(AdmittedSocket {
        stream,
        protocol,
        proof: proof.clone(),
        flow,
        scope,
    }))
}

fn prepare_preferred_flow(budget: ReceiveBudget) -> Result<(LanePlan, Flow), FlowError> {
    match prepare_flow(budget.clone(), LanePlan::Full) {
        Ok(flow) => Ok((LanePlan::Full, flow)),
        Err(FlowError::ReceiveLimit) => {
            prepare_flow(budget, LanePlan::ControlOnly).map(|flow| (LanePlan::ControlOnly, flow))
        }
        Err(error) => Err(error),
    }
}

fn prepare_flow(budget: ReceiveBudget, plan: LanePlan) -> Result<Flow, FlowError> {
    let mut flow = Flow::with_receive_budget(budget);
    for &(id, traffic) in plan.lanes() {
        flow.register(id, traffic)?;
    }
    Ok(flow)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Suffix {
    Ordinary,
    Exact(LanePlan),
    Flexible,
    Unknown,
}

fn receive<T: DeserializeOwned>(
    stream: &mut UnixStream,
    deadline: Instant,
    protocol: u16,
    maximum: usize,
) -> Result<(T, Suffix), EndpointError> {
    // Read exactly one length-delimited packet. Read-ahead here could
    // consume the first mux frame while changing the connection's reader.
    let mut reader = DeadlineReader::new(stream, deadline);
    let length = read_frame_length(&mut reader)?.ok_or(EndpointError::Closed)?;
    validate_frame_length(length, maximum)?;
    let mut payload = Vec::new();
    payload
        .try_reserve_exact(length)
        .map_err(|_| FrameError::Allocation { requested: length })?;
    payload.resize(length, 0);
    reader.read_exact(&mut payload)?;
    let (packet, suffix) = decoding_from(protocol, || postcard::take_from_bytes(&payload))
        .map_err(FrameError::from)?;
    let suffix = match suffix {
        [] => Suffix::Ordinary,
        bytes if bytes == FULL_MARKER => Suffix::Exact(LanePlan::Full),
        bytes if bytes == CONTROL_MARKER => Suffix::Exact(LanePlan::ControlOnly),
        bytes if bytes == FLEXIBLE_MARKER => Suffix::Flexible,
        _ => Suffix::Unknown,
    };
    Ok((packet, suffix))
}

#[cfg(feature = "host")]
fn send_reply(
    stream: &mut UnixStream,
    deadline: Instant,
    protocol: u16,
    proof: &HostSessionProof,
    request_id: u64,
    message: ServerMessage,
    trailer: &[u8],
) -> Result<(), EndpointError> {
    send(
        stream,
        deadline,
        protocol,
        MAX_AUTH_FRAME_BYTES,
        &ServerEnvelope {
            version: protocol,
            request_id: Some(request_id),
            proof: proof.clone(),
            message,
        },
        trailer,
    )
}

fn send(
    stream: &mut UnixStream,
    deadline: Instant,
    protocol: u16,
    maximum: usize,
    packet: &impl Serialize,
    trailer: &[u8],
) -> Result<(), EndpointError> {
    let mut wire = Vec::new();
    let length = encoding_for(protocol, || {
        encode_frame(&mut wire, maximum.saturating_sub(trailer.len()), packet)
    })?;
    let framed_length = length + trailer.len();
    wire.try_reserve_exact(trailer.len())
        .map_err(|_| FrameError::Allocation {
            requested: framed_length,
        })?;
    wire.extend_from_slice(trailer);
    wire[..LENGTH_PREFIX_BYTES].copy_from_slice(&(framed_length as u32).to_be_bytes());
    DeadlineWriter::new(stream, deadline).write_all(&wire)?;
    Ok(())
}

#[cfg(all(test, feature = "host"))]
mod tests;
