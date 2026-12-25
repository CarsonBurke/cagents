//! Length-prefixed postcard frame codec and bounded allocation helpers.

use std::io::{self, Read, Write};

use serde::{Serialize, de::DeserializeOwned};
use thiserror::Error;

use super::{MAX_FRAME_BYTES, PROTOCOL_VERSION, decoding_from, encoding_for};
#[cfg(feature = "host")]
use crate::model::HostSessionProof;

#[derive(Debug, Error)]
pub enum FrameError {
    #[error("I/O error while transferring IPC frame: {0}")]
    Io(#[from] io::Error),
    #[error("IPC frame length {actual} is outside 1..={maximum}")]
    InvalidLength { actual: usize, maximum: usize },
    #[error("could not allocate {requested} bytes for an IPC frame")]
    Allocation { requested: usize },
    #[error("invalid IPC payload: {0}")]
    InvalidPayload(#[from] postcard::Error),
}

/// Frame scratch space owned by one long-lived connection.
///
/// The two hot loops — the daemon's per-client writer and the UI's per-terminal
/// reader — move one frame at a time, so a single buffer per connection removes
/// the per-frame allocate-and-zero-fill that the stateless helpers below still
/// perform for cold paths and tests. The buffer also lets a write emit its
/// length prefix and payload in one `write_all`.
pub struct FrameCodec {
    // Already initialized through the largest recent frame. Only the current
    // frame's declared length is read or decoded.
    pub(super) read_buffer: Vec<u8>,
    pub(super) write_buffer: Vec<u8>,
    prefix: [u8; LENGTH_PREFIX_BYTES],
    prefix_read: usize,
    payload_length: Option<usize>,
    payload_read: usize,
    maximum: usize,
    protocol: u16,
    memory_id: u64,
    small_reads: u8,
    small_writes: u8,
}

// A codec moves from handshake into a reader thread. Pointer identity would
// leave a phantom owner at its former stack address in memory census traces.
fn next_memory_codec_id() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

// Normal interactive frames keep a reusable quarter-mebibyte allocation. A
// one-off transcript/image transfer must not permanently multiply its peak
// capacity across every attached chat. Eight consecutive frames at least four
// times smaller retire an outlier; interleaved snapshots/acknowledgements keep
// hot capacity. Hidden chat transports explicitly release their spare buffers.
pub(super) const FRAME_REUSE_FLOOR: usize = 256 * 1024;

fn shrink_frame_buffer(buffer: &mut Vec<u8>) {
    buffer.truncate(FRAME_REUSE_FLOOR);
    buffer.shrink_to(FRAME_REUSE_FLOOR);
}

fn recycle_frame_buffer(buffer: &mut Vec<u8>, completed_bytes: usize, small_frames: &mut u8) {
    if buffer.capacity() > FRAME_REUSE_FLOOR.max(completed_bytes.saturating_mul(4)) {
        *small_frames = small_frames.saturating_add(1);
        if *small_frames >= 8 {
            shrink_frame_buffer(buffer);
            *small_frames = 0;
        }
    } else {
        *small_frames = 0;
    }
}

impl FrameCodec {
    pub fn new(maximum: usize) -> Self {
        Self {
            read_buffer: Vec::new(),
            write_buffer: Vec::new(),
            prefix: [0; LENGTH_PREFIX_BYTES],
            prefix_read: 0,
            payload_length: None,
            payload_read: 0,
            maximum,
            protocol: PROTOCOL_VERSION,
            memory_id: next_memory_codec_id(),
            small_reads: 0,
            small_writes: 0,
        }
    }

    /// The protocol this connection speaks, for the envelopes written to it.
    pub fn protocol(&self) -> u16 {
        self.protocol
    }

    /// From here on reads and writes frames as a peer of `protocol` does. A new
    /// codec speaks this build's own.
    pub fn speak(&mut self, protocol: u16) {
        self.protocol = protocol;
    }

    #[cfg(all(test, any(feature = "host", feature = "ui")))]
    pub(crate) fn buffer_capacities_for_test(&self) -> (usize, usize) {
        (self.read_buffer.capacity(), self.write_buffer.capacity())
    }

    /// Release outlier scratch when a connection becomes hidden or idle.
    /// A timed-out partial frame remains intact until it is decoded.
    pub fn release_spare(&mut self) {
        if self.payload_length.is_none() && self.prefix_read == 0 {
            shrink_frame_buffer(&mut self.read_buffer);
            self.small_reads = 0;
        }
        self.write_buffer.clear();
        self.write_buffer.shrink_to(FRAME_REUSE_FLOOR);
        self.small_writes = 0;
        tracing::trace!(target: "cagents::memory", process_id = std::process::id(), owner = "ipc", codec = self.memory_id,
            read_capacity = self.read_buffer.capacity(), write_capacity = self.write_buffer.capacity());
    }

    pub fn read<T: DeserializeOwned>(
        &mut self,
        reader: &mut impl Read,
    ) -> Result<Option<T>, FrameError> {
        self.read_decoding(reader, |payload| Ok(postcard::from_bytes(payload)?))
    }

    pub fn read_decoding<T>(
        &mut self,
        reader: &mut impl Read,
        decode: impl FnOnce(&[u8]) -> Result<T, FrameError>,
    ) -> Result<Option<T>, FrameError> {
        let length = if let Some(length) = self.payload_length {
            length
        } else {
            while self.prefix_read < LENGTH_PREFIX_BYTES {
                match reader.read(&mut self.prefix[self.prefix_read..]) {
                    Ok(0) if self.prefix_read == 0 => return Ok(None),
                    Ok(0) => {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "truncated IPC frame length",
                        )
                        .into());
                    }
                    Ok(read) => self.prefix_read += read,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) => return Err(error.into()),
                }
            }
            let length = u32::from_be_bytes(self.prefix) as usize;
            validate_frame_length(length, self.maximum)?;
            if self.read_buffer.len() < length {
                self.read_buffer
                    .try_reserve(length - self.read_buffer.len())
                    .map_err(|_| FrameError::Allocation { requested: length })?;
                self.read_buffer.resize(length, 0);
            }
            self.payload_length = Some(length);
            length
        };
        while self.payload_read < length {
            match reader.read(&mut self.read_buffer[self.payload_read..length]) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "truncated IPC frame payload",
                    )
                    .into());
                }
                Ok(read) => self.payload_read += read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error.into()),
            }
        }
        let started =
            tracing::enabled!(target: "cagents::terminal_pipeline", tracing::Level::TRACE)
                .then(std::time::Instant::now);
        let payload = &self.read_buffer[..length];
        // One that speaks this build's own leaves a protocol that its caller
        // set for this read.
        let value = if self.protocol == PROTOCOL_VERSION {
            decode(payload)
        } else {
            decoding_from(self.protocol, || decode(payload))
        };
        self.prefix_read = 0;
        self.payload_length = None;
        self.payload_read = 0;
        if let Some(started) = started {
            tracing::trace!(target: "cagents::terminal_pipeline", stage = "ipc_decode", elapsed_ns = started.elapsed().as_nanos() as u64, bytes = length);
        }
        recycle_frame_buffer(&mut self.read_buffer, length, &mut self.small_reads);
        tracing::trace!(target: "cagents::memory", process_id = std::process::id(), owner = "ipc", codec = self.memory_id, read_capacity = self.read_buffer.capacity(), write_capacity = self.write_buffer.capacity());
        Ok(Some(value?))
    }

    /// Append an already encoded response after the ordinary envelope header.
    #[cfg(feature = "host")]
    pub fn write_encoded_response(
        &mut self,
        writer: &mut impl Write,
        version: u16,
        request_id: Option<u64>,
        proof: &HostSessionProof,
        response: &[u8],
    ) -> Result<(), FrameError> {
        // Response is the first ServerMessage variant. A unit enum emits only
        // its discriminant, leaving the response's bytes immediately after it.
        #[derive(Serialize)]
        enum MessagePrefix {
            Response,
        }
        encode_frame(
            &mut self.write_buffer,
            self.maximum,
            &(version, request_id, proof, MessagePrefix::Response),
        )?;
        let mut sink = CappedSink {
            buffer: &mut self.write_buffer,
            maximum: self.maximum,
            failure: None,
        };
        sink.write_all(response).map_err(FrameError::Io)?;
        let length = self.write_buffer.len() - LENGTH_PREFIX_BYTES;
        validate_frame_length(length, self.maximum)?;
        self.write_buffer[..LENGTH_PREFIX_BYTES].copy_from_slice(&(length as u32).to_be_bytes());
        writer.write_all(&self.write_buffer)?;
        writer.flush()?;
        self.write_buffer.clear();
        recycle_frame_buffer(&mut self.write_buffer, length, &mut self.small_writes);
        Ok(())
    }

    pub fn write<T: Serialize>(
        &mut self,
        writer: &mut impl Write,
        value: &T,
    ) -> Result<(), FrameError> {
        let started =
            tracing::enabled!(target: "cagents::terminal_pipeline", tracing::Level::TRACE)
                .then(std::time::Instant::now);
        let mut encode = || encode_frame(&mut self.write_buffer, self.maximum, value);
        let payload_length = if self.protocol == PROTOCOL_VERSION {
            encode()
        } else {
            encoding_for(self.protocol, encode)
        }?;
        self.write_buffer[..LENGTH_PREFIX_BYTES]
            .copy_from_slice(&(payload_length as u32).to_be_bytes());
        if let Some(started) = started {
            tracing::trace!(target: "cagents::terminal_pipeline", stage = "ipc_encode", elapsed_ns = started.elapsed().as_nanos() as u64, bytes = payload_length);
        }
        writer.write_all(&self.write_buffer)?;
        writer.flush()?;
        self.write_buffer.clear();
        recycle_frame_buffer(
            &mut self.write_buffer,
            payload_length,
            &mut self.small_writes,
        );
        tracing::trace!(target: "cagents::memory", process_id = std::process::id(), owner = "ipc", codec = self.memory_id, read_capacity = self.read_buffer.capacity(), write_capacity = self.write_buffer.capacity());
        Ok(())
    }

    /// Writes a frame prepared by a daemon publication writer.
    #[cfg(feature = "host")]
    pub fn write_preframed(
        &mut self,
        writer: &mut impl Write,
        frame: &EncodedFrame,
    ) -> Result<(), FrameError> {
        let length = frame.0.len() - LENGTH_PREFIX_BYTES;
        validate_frame_length(length, self.maximum)?;
        writer.write_all(&frame.0)?;
        writer.flush()?;
        recycle_frame_buffer(&mut self.write_buffer, length, &mut self.small_writes);
        tracing::trace!(target: "cagents::memory", process_id = std::process::id(), owner = "ipc", codec = self.memory_id, read_capacity = self.read_buffer.capacity(), write_capacity = self.write_buffer.capacity());
        Ok(())
    }
}

impl Drop for FrameCodec {
    fn drop(&mut self) {
        tracing::trace!(target: "cagents::memory", process_id = std::process::id(), owner = "ipc", codec = self.memory_id,
            released = true, read_capacity = 0usize, write_capacity = 0usize);
    }
}

pub(super) const LENGTH_PREFIX_BYTES: usize = 4;

/// An immutable postcard frame, including its validated length prefix.
#[cfg(feature = "host")]
#[derive(Debug)]
pub struct EncodedFrame(Vec<u8>);

#[cfg(feature = "host")]
impl EncodedFrame {
    pub fn new(value: &impl Serialize) -> Result<Self, FrameError> {
        let started =
            tracing::enabled!(target: "cagents::terminal_pipeline", tracing::Level::TRACE)
                .then(std::time::Instant::now);
        let mut bytes = Vec::new();
        let length = encode_frame(&mut bytes, MAX_FRAME_BYTES, value)?;
        bytes[..LENGTH_PREFIX_BYTES].copy_from_slice(&(length as u32).to_be_bytes());
        if let Some(started) = started {
            tracing::trace!(target: "cagents::terminal_pipeline", stage = "ipc_encode", elapsed_ns = started.elapsed().as_nanos() as u64, bytes = length);
        }
        Ok(Self(bytes))
    }
}

pub fn read_frame<T: DeserializeOwned>(reader: &mut impl Read) -> Result<Option<T>, FrameError> {
    read_frame_with_limit(reader, MAX_FRAME_BYTES)
}

pub fn read_frame_with_limit<T: DeserializeOwned>(
    reader: &mut impl Read,
    maximum: usize,
) -> Result<Option<T>, FrameError> {
    read_frame_decoding(reader, maximum, |payload| {
        Ok(postcard::from_bytes(payload)?)
    })
}

pub(super) fn read_frame_decoding<T>(
    reader: &mut impl Read,
    maximum: usize,
    decode: impl FnOnce(&[u8]) -> Result<T, FrameError>,
) -> Result<Option<T>, FrameError> {
    let Some(length) = read_frame_length(reader)? else {
        return Ok(None);
    };
    validate_frame_length(length, maximum)?;
    let mut payload = Vec::new();
    payload
        .try_reserve_exact(length)
        .map_err(|_| FrameError::Allocation { requested: length })?;
    payload.resize(length, 0);
    reader.read_exact(&mut payload)?;
    decode(&payload).map(Some)
}

/// Reads the big-endian length prefix, returning `None` only for a clean
/// end-of-stream before any prefix byte arrived.
fn read_frame_length(reader: &mut impl Read) -> Result<Option<usize>, FrameError> {
    let mut prefix = [0u8; LENGTH_PREFIX_BYTES];
    let mut offset = 0;
    while offset < prefix.len() {
        match reader.read(&mut prefix[offset..]) {
            Ok(0) if offset == 0 => return Ok(None),
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated IPC frame length",
                )
                .into());
            }
            Ok(read) => offset += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(Some(u32::from_be_bytes(prefix) as usize))
}

/// Serializes `value` into `buffer` after a reserved length prefix, enforcing
/// `maximum` on the payload, and returns the payload length.
///
/// The prefix is reserved up front so the caller can patch it in place and emit
/// the whole frame with one `write_all`. The cap is enforced by a capped
/// `io::Write` sink rather than after the fact, so a hostile or buggy payload
/// can never allocate past the limit.
pub(super) fn encode_frame<T: Serialize>(
    buffer: &mut Vec<u8>,
    maximum: usize,
    value: &T,
) -> Result<usize, FrameError> {
    buffer.clear();
    buffer.extend_from_slice(&[0; LENGTH_PREFIX_BYTES]);
    let mut sink = CappedSink {
        buffer,
        maximum,
        failure: None,
    };
    if let Err(error) = postcard::to_io(value, &mut sink) {
        return Err(match sink.failure {
            Some(CappedSinkFailure::TooLarge { attempted }) => FrameError::InvalidLength {
                actual: attempted,
                maximum,
            },
            Some(CappedSinkFailure::Allocation { requested }) => {
                FrameError::Allocation { requested }
            }
            None => FrameError::InvalidPayload(error),
        });
    }
    let payload_length = buffer.len() - LENGTH_PREFIX_BYTES;
    validate_frame_length(payload_length, maximum)?;
    Ok(payload_length)
}

#[derive(Clone, Copy)]
enum CappedSinkFailure {
    TooLarge { attempted: usize },
    Allocation { requested: usize },
}

/// An `io::Write` sink that appends to a caller-owned buffer and refuses to
/// grow past `maximum` payload bytes.
struct CappedSink<'buffer> {
    buffer: &'buffer mut Vec<u8>,
    maximum: usize,
    failure: Option<CappedSinkFailure>,
}

impl Write for CappedSink<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let payload_length = self.buffer.len() - LENGTH_PREFIX_BYTES;
        let Some(required) = payload_length.checked_add(bytes.len()) else {
            self.failure = Some(CappedSinkFailure::TooLarge {
                attempted: usize::MAX,
            });
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "IPC frame length overflow",
            ));
        };
        if required > self.maximum {
            self.failure = Some(CappedSinkFailure::TooLarge {
                attempted: required,
            });
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "IPC frame exceeds its maximum length",
            ));
        }
        if self.buffer.try_reserve(bytes.len()).is_err() {
            self.failure = Some(CappedSinkFailure::Allocation {
                requested: required + LENGTH_PREFIX_BYTES,
            });
            return Err(io::Error::new(
                io::ErrorKind::OutOfMemory,
                "could not allocate IPC frame",
            ));
        }
        self.buffer.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub fn write_frame<T: Serialize>(writer: &mut impl Write, value: &T) -> Result<(), FrameError> {
    let mut buffer = Vec::new();
    let payload_length = encode_frame(&mut buffer, MAX_FRAME_BYTES, value)?;
    buffer[..LENGTH_PREFIX_BYTES].copy_from_slice(&(payload_length as u32).to_be_bytes());
    writer.write_all(&buffer)?;
    writer.flush()?;
    Ok(())
}

/// Writes a payload that is already encoded.
pub(super) fn write_payload(writer: &mut impl Write, payload: &[u8]) -> Result<(), FrameError> {
    validate_frame_length(payload.len(), MAX_FRAME_BYTES)?;
    let mut frame = Vec::with_capacity(LENGTH_PREFIX_BYTES + payload.len());
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.extend_from_slice(payload);
    writer.write_all(&frame)?;
    writer.flush()?;
    Ok(())
}

fn validate_frame_length(length: usize, maximum: usize) -> Result<(), FrameError> {
    if length == 0 || length > maximum {
        return Err(FrameError::InvalidLength {
            actual: length,
            maximum,
        });
    }
    Ok(())
}
