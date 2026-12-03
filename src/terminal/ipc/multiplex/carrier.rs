//! Carry one ordinary IPC request and one correlated reply on an admitted lane.
//!
//! The connection owner binds its daemon proof after negotiation and keeps
//! the same buffer budget across reconnects. Daemon dispatch still owns
//! authentication, authorization and operation semantics.

use std::{
    num::NonZeroU64,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use serde::{Serialize, de::DeserializeOwned};
use thiserror::Error;
use tokio::sync::Notify;

use crate::model::HostSessionProof;

use super::super::{
    ClientEnvelope, ClientRequest, FrameError, LENGTH_PREFIX_BYTES, MAX_CLIENT_FRAME_BYTES,
    MAX_FRAME_BYTES, ProtocolError, ServerEnvelope, ServerMessage, ServerResponse,
    client_session::validate_reply, decoding_from, encode_frame, encoding_for,
    validate_frame_length,
};
use super::{
    Traffic,
    driver::{Lane, LaneError, LaneEvent},
};

const CONTROL_FRAME_BYTES: usize = 64 * 1024;
const CONTROL_BUFFER_RESERVE: usize = 256 * 1024;
const MAX_BUFFER_BYTES: usize =
    2 * (MAX_FRAME_BYTES + LENGTH_PREFIX_BYTES) + CONTROL_BUFFER_RESERVE;

/// Bounds the logical encoded bytes held for sends and receives. Retaining
/// this across reconnects also charges frames still owned by the prior task.
#[derive(Clone, Default)]
pub struct BufferBudget(Arc<AtomicUsize>);

impl BufferBudget {
    fn reserve(&self, bytes: usize, traffic: Traffic) -> Result<Reservation, CarrierError> {
        let limit = match traffic {
            Traffic::Control => MAX_BUFFER_BYTES,
            Traffic::Bulk => MAX_BUFFER_BYTES - CONTROL_BUFFER_RESERVE,
        };
        self.0
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(bytes).filter(|next| *next <= limit)
            })
            .map_err(|_| CarrierError::BufferLimit)?;
        Ok(Reservation {
            budget: self.clone(),
            bytes,
        })
    }
}

struct Reservation {
    budget: BufferBudget,
    bytes: usize,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.budget.0.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

#[derive(Debug, Error)]
pub enum CarrierError {
    #[error("a unary carrier requires a protocol and complete daemon proof")]
    IncompleteBinding,
    #[error("the logical lane belongs to a different physical connection")]
    DifferentConnection,
    #[error("the daemon unary frame buffer limit was reached")]
    BufferLimit,
    #[error("the daemon unary lane ended before completing its frame")]
    IncompleteFrame,
    #[error("the daemon unary lane was interrupted")]
    Interrupted,
    #[error("the unary lane carried unexpected bytes or a different envelope identity")]
    InvalidEnvelope,
    #[error(transparent)]
    Frame(#[from] FrameError),
    #[error(transparent)]
    Lane(#[from] LaneError),
    #[error("the daemon refused the request ({:?}): {}", .0.code, .0.message)]
    Refused(ProtocolError),
}

pub struct Carrier {
    epoch: Arc<()>,
    protocol: u16,
    proof: HostSessionProof,
    budget: BufferBudget,
}

impl Carrier {
    pub fn bind(
        lane: &Lane,
        protocol: u16,
        proof: HostSessionProof,
        budget: BufferBudget,
    ) -> Result<Self, CarrierError> {
        if protocol == 0 || !proof.is_complete() {
            return Err(CarrierError::IncompleteBinding);
        }
        Ok(Self {
            epoch: Arc::clone(lane.epoch()),
            protocol,
            proof,
            budget,
        })
    }

    /// Takes ownership of the lane so a cancelled call drops it. The caller
    /// decides how to resolve a lost outcome.
    pub async fn call(
        &self,
        mut lane: Lane,
        request_id: NonZeroU64,
        request: ClientRequest,
    ) -> Result<ServerResponse, CarrierError> {
        self.check_lane(&lane)?;
        if matches!(request, ClientRequest::Connect { .. }) {
            return Err(CarrierError::InvalidEnvelope);
        }
        let request_id = request_id.get();
        self.send(
            &mut lane,
            MAX_CLIENT_FRAME_BYTES,
            &ClientEnvelope {
                version: self.protocol,
                request_id,
                proof: Some(self.proof.clone()),
                request,
            },
        )
        .await?;
        let reply: ServerEnvelope = self.receive(&mut lane, MAX_FRAME_BYTES).await?;
        validate_reply(&reply, self.protocol, request_id)
            .map_err(|_| CarrierError::InvalidEnvelope)?;
        if reply.proof != self.proof {
            return Err(CarrierError::InvalidEnvelope);
        }
        match reply.message {
            ServerMessage::Response {
                response: ServerResponse::Connected { .. },
            } => Err(CarrierError::InvalidEnvelope),
            ServerMessage::Response { response } => Ok(response),
            ServerMessage::Error(error) => Err(CarrierError::Refused(error)),
            _ => Err(CarrierError::InvalidEnvelope),
        }
    }

    /// Decode one proof-bound request on a lane already admitted for this
    /// peer. The daemon command handler must still authorize the operation.
    pub async fn accept(&self, mut lane: Lane) -> Result<Incoming<'_>, CarrierError> {
        self.check_lane(&lane)?;
        let envelope: ClientEnvelope = self.receive(&mut lane, MAX_CLIENT_FRAME_BYTES).await?;
        let request_id =
            NonZeroU64::new(envelope.request_id).ok_or(CarrierError::InvalidEnvelope)?;
        if envelope.version != self.protocol
            || envelope.proof.as_ref() != Some(&self.proof)
            || matches!(&envelope.request, ClientRequest::Connect { .. })
        {
            return Err(CarrierError::InvalidEnvelope);
        }
        Ok(Incoming {
            carrier: self,
            lane,
            request_id,
            request: envelope.request,
        })
    }

    fn check_lane(&self, lane: &Lane) -> Result<(), CarrierError> {
        if Arc::ptr_eq(&self.epoch, lane.epoch()) {
            Ok(())
        } else {
            Err(CarrierError::DifferentConnection)
        }
    }

    async fn send(
        &self,
        lane: &mut Lane,
        maximum: usize,
        message: &impl Serialize,
    ) -> Result<(), CarrierError> {
        let traffic = lane.traffic();
        let maximum = frame_limit(traffic, maximum);
        {
            let _reservation = self
                .budget
                .reserve(maximum + LENGTH_PREFIX_BYTES, traffic)?;
            let mut wire = Vec::new();
            let length = encoding_for(self.protocol, || encode_frame(&mut wire, maximum, message))?;
            wire[..LENGTH_PREFIX_BYTES].copy_from_slice(&(length as u32).to_be_bytes());
            let wake = Arc::new(Notify::new());
            for chunk in wire.chunks(traffic.max_chunk_bytes()) {
                lane.queue_wait(chunk, &wake).await?;
            }
        }
        lane.finish_flushed().await?;
        Ok(())
    }

    async fn receive<T: DeserializeOwned>(
        &self,
        lane: &mut Lane,
        maximum: usize,
    ) -> Result<T, CarrierError> {
        let traffic = lane.traffic();
        let maximum = frame_limit(traffic, maximum);
        let mut prefix = [0; LENGTH_PREFIX_BYTES];
        let mut prefix_read = 0;
        let mut body = None;
        loop {
            match lane.receive().await {
                Some(LaneEvent::Data(chunk)) => {
                    let bytes = chunk.bytes();
                    let prefix_bytes = (LENGTH_PREFIX_BYTES - prefix_read).min(bytes.len());
                    prefix[prefix_read..prefix_read + prefix_bytes]
                        .copy_from_slice(&bytes[..prefix_bytes]);
                    prefix_read += prefix_bytes;
                    if prefix_read < LENGTH_PREFIX_BYTES {
                        continue;
                    }
                    let length = u32::from_be_bytes(prefix) as usize;
                    if body.is_none() {
                        validate_frame_length(length, maximum)?;
                        body = Some(FrameBuffer::new(&self.budget, traffic, length)?);
                    }
                    body.as_mut()
                        .unwrap()
                        .append(&bytes[prefix_bytes..], length)?;
                    // Dropping the chunk returns transport credit even when
                    // this envelope spans several receive windows.
                }
                Some(LaneEvent::Finished) => {
                    let body = body.ok_or(CarrierError::IncompleteFrame)?;
                    if body.bytes.len() != u32::from_be_bytes(prefix) as usize {
                        return Err(CarrierError::IncompleteFrame);
                    }
                    let (message, extra) =
                        decoding_from(self.protocol, || postcard::take_from_bytes(&body.bytes))
                            .map_err(FrameError::from)?;
                    if !extra.is_empty() {
                        return Err(CarrierError::InvalidEnvelope);
                    }
                    return Ok(message);
                }
                Some(LaneEvent::Cancelled) | None => return Err(CarrierError::Interrupted),
            }
        }
    }
}

pub struct Incoming<'a> {
    carrier: &'a Carrier,
    lane: Lane,
    request_id: NonZeroU64,
    request: ClientRequest,
}

impl Incoming<'_> {
    pub fn request(&self) -> &ClientRequest {
        &self.request
    }

    pub async fn reply(
        mut self,
        outcome: Result<ServerResponse, ProtocolError>,
    ) -> Result<(), CarrierError> {
        let message = match outcome {
            Ok(ServerResponse::Connected { .. }) => return Err(CarrierError::InvalidEnvelope),
            Ok(response) => ServerMessage::Response { response },
            Err(error) => ServerMessage::Error(error),
        };
        self.carrier
            .send(
                &mut self.lane,
                MAX_FRAME_BYTES,
                &ServerEnvelope {
                    version: self.carrier.protocol,
                    request_id: Some(self.request_id.get()),
                    proof: self.carrier.proof.clone(),
                    message,
                },
            )
            .await
    }
}

struct FrameBuffer {
    bytes: Vec<u8>,
    _reservation: Reservation,
}

impl FrameBuffer {
    fn new(budget: &BufferBudget, traffic: Traffic, length: usize) -> Result<Self, CarrierError> {
        let reservation = budget.reserve(length, traffic)?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(length)
            .map_err(|_| FrameError::Allocation { requested: length })?;
        Ok(Self {
            bytes,
            _reservation: reservation,
        })
    }

    fn append(&mut self, bytes: &[u8], limit: usize) -> Result<(), CarrierError> {
        if self.bytes.len() + bytes.len() > limit {
            return Err(CarrierError::InvalidEnvelope);
        }
        self.bytes.extend_from_slice(bytes);
        Ok(())
    }
}

fn frame_limit(traffic: Traffic, maximum: usize) -> usize {
    match traffic {
        Traffic::Control => maximum.min(CONTROL_FRAME_BYTES),
        Traffic::Bulk => maximum,
    }
}

#[cfg(test)]
mod tests;
