//! Flow control for an authenticated daemon connection carrying logical streams.
//!
//! Both peers register streams in increasing id order after admission, using
//! the traffic class granted by the daemon. An application can keep its
//! existing request ids inside a stream. The codec begins after negotiation,
//! so legacy connections keep their original parser and authority checks.
//!
//! One connection owner feeds received frames and takes at most one outgoing
//! frame at a time. It finishes writing that frame before taking the next.
//! Stream consumers return credit when they release a received chunk. They can
//! pause independently without parking the connection's reader or writer.

use std::{
    collections::{BTreeMap, VecDeque},
    io::{Read, Write},
    num::NonZeroU32,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::{FrameCodec, FrameError};

#[cfg(any(feature = "host", feature = "ui"))]
pub mod carrier;
#[cfg(any(feature = "host", feature = "ui"))]
pub mod driver;
#[cfg(any(feature = "host", feature = "ui"))]
pub mod endpoint;
pub mod negotiation;

pub const MAX_CHUNK_BYTES: usize = 64 * 1024;
const MAX_FRAME_BYTES: usize = MAX_CHUNK_BYTES + 32;
const MAX_STREAMS: usize = 256;
const CONTROL_WINDOW: u32 = 32 * 1024;
const BULK_WINDOW: u32 = 256 * 1024;
// Charge bookkeeping as well as payload, including for one-byte chunks.
const CHUNK_OVERHEAD: usize = 64;
const MAX_QUEUED_BYTES: usize = 2 * 1024 * 1024;
const MAX_RECEIVE_BYTES: usize = 32 * 1024 * 1024;
const CONTROL_RESERVE: usize = 256 * 1024;
const MAX_QUEUED_CHUNKS: usize = 256;
const RESERVED_CONTROL_CHUNKS: usize = 32;
const MAX_CONTROL_BURST: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Traffic {
    Control,
    Bulk,
}

impl Traffic {
    fn window(self) -> u32 {
        match self {
            Self::Control => CONTROL_WINDOW,
            Self::Bulk => BULK_WINDOW,
        }
    }

    pub fn max_chunk_bytes(self) -> usize {
        MAX_CHUNK_BYTES.min(self.window() as usize - CHUNK_OVERHEAD)
    }
}

pub type StreamId = NonZeroU32;

#[derive(Deserialize, Serialize)]
pub enum Frame {
    Data {
        stream: StreamId,
        #[serde(with = "serde_bytes")]
        bytes: Vec<u8>,
    },
    Credit {
        stream: StreamId,
        amount: NonZeroU32,
    },
    Finish {
        stream: StreamId,
    },
    Cancel {
        stream: StreamId,
    },
}

impl Frame {
    fn stream(&self) -> StreamId {
        match self {
            Self::Data { stream, .. }
            | Self::Credit { stream, .. }
            | Self::Finish { stream }
            | Self::Cancel { stream } => *stream,
        }
    }
}

/// A physical reader and writer each own a codec, so a partial read never
/// prevents the driver from emitting an unrelated frame.
pub struct Codec(FrameCodec);

impl Default for Codec {
    fn default() -> Self {
        Self(FrameCodec::new(MAX_FRAME_BYTES))
    }
}

impl Codec {
    pub fn read(&mut self, reader: &mut impl Read) -> Result<Option<Frame>, FrameError> {
        self.0.read(reader)
    }

    pub fn write(&mut self, writer: &mut impl Write, frame: &Frame) -> Result<(), FrameError> {
        self.0.write(writer, frame)
    }
}

#[derive(Debug, PartialEq, Eq, Error)]
pub enum FlowError {
    #[error("multiplex stream id has already been used")]
    ReusedStream,
    #[error("multiplex stream limit reached")]
    StreamLimit,
    #[error("multiplex receive capacity reached")]
    ReceiveLimit,
    #[error("unknown multiplex stream")]
    UnknownStream,
    #[error("multiplex stream is closed for sending")]
    StreamClosed,
    #[error("multiplex chunk is empty or too large")]
    ChunkSize,
    #[error("multiplex stream exceeded its byte credit")]
    InvalidCredit,
    #[error("multiplex stream has no write capacity available")]
    WouldBlock,
}

/// Keep one receive budget across reconnects. Old chunks hold their original
/// reservations until the consumers release them.
#[derive(Clone, Default)]
pub struct ReceiveBudget(Arc<AtomicUsize>);

struct ReceiveGrant {
    budget: ReceiveBudget,
    amount: usize,
}

impl ReceiveGrant {
    fn acquire(traffic: Traffic, budget: &ReceiveBudget) -> Result<Arc<Self>, FlowError> {
        let amount = traffic.window() as usize;
        let limit = match traffic {
            Traffic::Control => MAX_RECEIVE_BYTES,
            Traffic::Bulk => MAX_RECEIVE_BYTES - CONTROL_RESERVE,
        };
        budget
            .0
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                let requested = used + amount;
                (requested <= limit).then_some(requested)
            })
            .map_err(|_| FlowError::ReceiveLimit)?;
        Ok(Arc::new(Self {
            budget: budget.clone(),
            amount,
        }))
    }
}

impl Drop for ReceiveGrant {
    fn drop(&mut self) {
        self.budget.0.fetch_sub(self.amount, Ordering::Relaxed);
    }
}

/// The receiving application returns this buffer to the connection to grant
/// credit. Closing the stream and dropping the buffer releases its capacity.
pub struct Chunk {
    stream: StreamId,
    amount: u32,
    bytes: Vec<u8>,
    // Release the bytes before returning the associated grant.
    grant: Arc<ReceiveGrant>,
}

impl Chunk {
    pub fn stream(&self) -> StreamId {
        self.stream
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}

pub enum Received {
    Data(Chunk),
    Finished(StreamId),
    Cancelled(StreamId),
    Transport,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SendState {
    Open,
    Finishing,
    Finished,
    Cancelled,
}

struct Stream {
    traffic: Traffic,
    receive_grant: Option<Arc<ReceiveGrant>>,
    send: SendState,
    remote_finished: bool,
    send_credit: u32,
    sent_uncredited: u32,
    receive_credit: u32,
    pending_credit: u32,
    data: VecDeque<Vec<u8>>,
}

impl Stream {
    fn new(traffic: Traffic, receive_grant: Arc<ReceiveGrant>) -> Self {
        Self {
            traffic,
            receive_grant: Some(receive_grant),
            send: SendState::Open,
            remote_finished: false,
            send_credit: traffic.window(),
            sent_uncredited: 0,
            receive_credit: traffic.window(),
            pending_credit: 0,
            data: VecDeque::new(),
        }
    }
}

/// Each stream has a byte window. The writer additionally caps aggregate
/// queued bytes and frame count, reserving space for control requests even
/// when bulk streams fill their allowance. Credits coalesce per stream and
/// cancellation can always run ahead of queued payload.
pub struct Flow {
    receive_budget: ReceiveBudget,
    streams: BTreeMap<StreamId, Stream>,
    highest: Option<StreamId>,
    credit_or_cancel: VecDeque<StreamId>,
    control: VecDeque<StreamId>,
    bulk: VecDeque<StreamId>,
    queued_bytes: usize,
    queued_chunks: usize,
    transport_burst: usize,
    control_burst: usize,
}

impl Default for Flow {
    fn default() -> Self {
        Self::with_receive_budget(ReceiveBudget::default())
    }
}

impl Flow {
    pub fn with_receive_budget(receive_budget: ReceiveBudget) -> Self {
        Self {
            receive_budget,
            streams: BTreeMap::new(),
            highest: None,
            credit_or_cancel: VecDeque::new(),
            control: VecDeque::new(),
            bulk: VecDeque::new(),
            queued_bytes: 0,
            queued_chunks: 0,
            transport_burst: 0,
            control_burst: 0,
        }
    }

    pub fn register(&mut self, id: StreamId, traffic: Traffic) -> Result<(), FlowError> {
        if self.highest.is_some_and(|highest| id <= highest) {
            return Err(FlowError::ReusedStream);
        }
        if self.streams.len() == MAX_STREAMS {
            return Err(FlowError::StreamLimit);
        }
        let receive_grant = ReceiveGrant::acquire(traffic, &self.receive_budget)?;
        self.streams.insert(id, Stream::new(traffic, receive_grant));
        self.highest = Some(id);
        Ok(())
    }

    pub fn queue_data(&mut self, id: StreamId, bytes: &[u8]) -> Result<(), FlowError> {
        let stream = self.streams.get_mut(&id).ok_or(FlowError::UnknownStream)?;
        let amount = Self::admit_data(stream, bytes.len(), self.queued_bytes, self.queued_chunks)?;
        stream.send_credit -= amount;
        self.queued_bytes += amount as usize;
        self.queued_chunks += 1;
        let was_idle = stream.data.is_empty();
        stream.data.push_back(bytes.to_vec());
        let traffic = stream.traffic;
        if was_idle {
            self.ready(traffic).push_back(id);
        }
        Ok(())
    }

    #[cfg(any(feature = "host", feature = "ui"))]
    fn check_send(&self, id: StreamId, length: usize) -> Result<(), FlowError> {
        let stream = self.streams.get(&id).ok_or(FlowError::UnknownStream)?;
        Self::admit_data(stream, length, self.queued_bytes, self.queued_chunks).map(|_| ())
    }

    fn admit_data(
        stream: &Stream,
        length: usize,
        queued_bytes: usize,
        queued_chunks: usize,
    ) -> Result<u32, FlowError> {
        if stream.send != SendState::Open {
            return Err(FlowError::StreamClosed);
        }
        if length == 0 || length > stream.traffic.max_chunk_bytes() {
            return Err(FlowError::ChunkSize);
        }
        let amount = (length + CHUNK_OVERHEAD) as u32;
        let (byte_limit, chunk_limit) = match stream.traffic {
            Traffic::Control => (MAX_QUEUED_BYTES, MAX_QUEUED_CHUNKS),
            Traffic::Bulk => (
                MAX_QUEUED_BYTES - CONTROL_RESERVE,
                MAX_QUEUED_CHUNKS - RESERVED_CONTROL_CHUNKS,
            ),
        };
        if amount > stream.send_credit
            || queued_bytes + amount as usize > byte_limit
            || queued_chunks >= chunk_limit
        {
            return Err(FlowError::WouldBlock);
        }

        Ok(amount)
    }

    /// Order completion behind the stream's accepted data. The peer may
    /// continue its half of the stream after receiving Finish.
    pub fn finish(&mut self, id: StreamId) -> Result<(), FlowError> {
        let stream = self.streams.get_mut(&id).ok_or(FlowError::UnknownStream)?;
        if stream.send != SendState::Open {
            return Err(FlowError::StreamClosed);
        }
        stream.send = SendState::Finishing;
        let traffic = stream.traffic;
        if stream.data.is_empty() {
            self.ready(traffic).push_back(id);
        }
        Ok(())
    }

    /// Abandon both halves. This stops unsent payload and ends delivery.
    /// It makes no claim about whether the peer already executed a request.
    pub fn cancel(&mut self, id: StreamId) -> Result<(), FlowError> {
        let stream = self.streams.get_mut(&id).ok_or(FlowError::UnknownStream)?;
        if stream.send == SendState::Cancelled {
            return Ok(());
        }
        stream.send = SendState::Cancelled;
        stream.receive_grant = None;
        let traffic = stream.traffic;
        if stream.pending_credit == 0 {
            self.credit_or_cancel.push_back(id);
        }
        stream.pending_credit = 0;
        self.discard_data(id, traffic);
        Ok(())
    }

    pub fn receive(&mut self, frame: Frame) -> Result<Received, FlowError> {
        let id = frame.stream();
        let Some(stream) = self.streams.get_mut(&id) else {
            // An in-flight frame can follow a cancellation in the opposite
            // direction. No old id can claim a new stream on this socket.
            return if self.highest.is_some_and(|highest| id <= highest) {
                Ok(Received::Transport)
            } else {
                Err(FlowError::UnknownStream)
            };
        };
        if stream.send == SendState::Cancelled {
            return Ok(Received::Transport);
        }
        match frame {
            Frame::Data { bytes, .. } => {
                if stream.remote_finished {
                    return Err(FlowError::StreamClosed);
                }
                let grant = stream
                    .receive_grant
                    .as_ref()
                    .ok_or(FlowError::StreamClosed)?;
                let amount = chunk_amount(&bytes)?;
                stream.receive_credit = stream
                    .receive_credit
                    .checked_sub(amount)
                    .ok_or(FlowError::InvalidCredit)?;
                Ok(Received::Data(Chunk {
                    grant: Arc::clone(grant),
                    stream: id,
                    amount,
                    bytes,
                }))
            }
            Frame::Credit { amount, .. } => {
                let amount = amount.get();
                stream.sent_uncredited = stream
                    .sent_uncredited
                    .checked_sub(amount)
                    .ok_or(FlowError::InvalidCredit)?;
                stream.send_credit += amount;
                Ok(Received::Transport)
            }
            Frame::Finish { .. } => {
                if stream.remote_finished {
                    return Err(FlowError::StreamClosed);
                }
                stream.remote_finished = true;
                if stream.send == SendState::Finished {
                    self.retire(id);
                }
                Ok(Received::Finished(id))
            }
            Frame::Cancel { .. } => {
                self.retire(id);
                Ok(Received::Cancelled(id))
            }
        }
    }

    pub fn consumed(&mut self, chunk: Chunk) {
        let Some(stream) = self.streams.get_mut(&chunk.stream) else {
            return;
        };
        let Some(grant) = &stream.receive_grant else {
            return;
        };
        if !Arc::ptr_eq(&chunk.grant, grant) || stream.remote_finished {
            return;
        }
        if stream.pending_credit == 0 {
            self.credit_or_cancel.push_back(chunk.stream);
        }
        stream.pending_credit += chunk.amount;
    }

    #[cfg(any(feature = "host", feature = "ui"))]
    fn has_pending_frames(&self) -> bool {
        !(self.credit_or_cancel.is_empty() && self.control.is_empty() && self.bulk.is_empty())
    }

    /// Select one frame. The driver must complete its write or discard the
    /// connection, since the peer may have consumed a partial frame.
    pub fn next_frame(&mut self) -> Option<Frame> {
        if (self.transport_burst < MAX_CONTROL_BURST
            || (self.control.is_empty() && self.bulk.is_empty()))
            && let Some(id) = self.credit_or_cancel.pop_front()
        {
            self.transport_burst = (self.transport_burst + 1).min(MAX_CONTROL_BURST);
            let stream = self.streams.get_mut(&id).unwrap();
            if stream.send == SendState::Cancelled {
                self.retire(id);
                return Some(Frame::Cancel { stream: id });
            }
            let amount = NonZeroU32::new(std::mem::take(&mut stream.pending_credit)).unwrap();
            stream.receive_credit += amount.get();
            return Some(Frame::Credit { stream: id, amount });
        }
        self.transport_burst = 0;

        let traffic = if !self.control.is_empty()
            && (self.control_burst < MAX_CONTROL_BURST || self.bulk.is_empty())
        {
            self.control_burst = (self.control_burst + 1).min(MAX_CONTROL_BURST);
            Traffic::Control
        } else {
            self.control_burst = 0;
            Traffic::Bulk
        };
        let id = self.ready(traffic).pop_front()?;
        let stream = self.streams.get_mut(&id).unwrap();
        if let Some(bytes) = stream.data.pop_front() {
            let amount = bytes.len() + CHUNK_OVERHEAD;
            self.queued_bytes -= amount;
            self.queued_chunks -= 1;
            stream.sent_uncredited += amount as u32;
            if !stream.data.is_empty() || stream.send == SendState::Finishing {
                self.ready(traffic).push_back(id);
            }
            return Some(Frame::Data { stream: id, bytes });
        }
        debug_assert!(stream.send == SendState::Finishing);
        stream.send = SendState::Finished;
        if stream.remote_finished {
            self.retire(id);
        }
        Some(Frame::Finish { stream: id })
    }

    fn ready(&mut self, traffic: Traffic) -> &mut VecDeque<StreamId> {
        match traffic {
            Traffic::Control => &mut self.control,
            Traffic::Bulk => &mut self.bulk,
        }
    }

    fn discard_data(&mut self, id: StreamId, traffic: Traffic) {
        for bytes in self.streams.get_mut(&id).unwrap().data.drain(..) {
            self.queued_bytes -= bytes.len() + CHUNK_OVERHEAD;
            self.queued_chunks -= 1;
        }
        self.ready(traffic).retain(|queued| *queued != id);
    }

    fn retire(&mut self, id: StreamId) {
        let traffic = self.streams[&id].traffic;
        self.discard_data(id, traffic);
        self.credit_or_cancel.retain(|queued| *queued != id);
        self.streams.remove(&id);
    }
}

fn chunk_amount(bytes: &[u8]) -> Result<u32, FlowError> {
    if bytes.is_empty() || bytes.len() > MAX_CHUNK_BYTES {
        return Err(FlowError::ChunkSize);
    }
    Ok((bytes.len() + CHUNK_OVERHEAD) as u32)
}

#[cfg(all(test, any(feature = "host", feature = "ui")))]
mod reconnect;

#[cfg(test)]
mod tests;
