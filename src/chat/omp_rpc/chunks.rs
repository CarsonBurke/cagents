//! OMP RPC v2 sends the chunks of each logical frame in order, without
//! interleaving other frames. Keep one assembly buffer per connection.

use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::Value;

const MAX_CHUNK_ID_BYTES: usize = 128;

#[derive(Clone, Copy)]
struct Limits {
    frame: usize,
    chunk: usize,
    child_history: usize,
}

const RPC_V2: Limits = Limits {
    frame: 64 * 1024 * 1024,
    chunk: 256 * 1024,
    child_history: 16 * 1024 * 1024,
};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Chunk {
    chunk_id: String,
    index: usize,
    count: usize,
    byte_length: usize,
    data: String,
}

struct Sequence {
    id: String,
    next: usize,
    count: usize,
    bytes: usize,
    received: usize,
    buffer: Vec<u8>,
    /// A correlated child preview keeps only the current decoded chunk.
    skip_child: Option<String>,
}

/// What one frame off the wire completes.
pub enum Read {
    Pending,
    Frame(Value),
    SkippedChild(String),
}

/// Assembles chunked frames; any other frame passes through.
pub struct Reader {
    pending: Option<Sequence>,
    limits: Limits,
}

impl Default for Reader {
    fn default() -> Self {
        Self {
            pending: None,
            limits: RPC_V2,
        }
    }
}

impl Reader {
    /// A reader for smaller frames than Omp's, which tests can fill.
    pub fn with_limits(frame: usize, chunk: usize, child_history: usize) -> Self {
        Self {
            pending: None,
            limits: Limits {
                frame,
                chunk,
                child_history,
            },
        }
    }

    /// Takes the next frame Omp wrote. `optional_child` names the request a
    /// frame too long to keep answers, from its first bytes, if its body can
    /// be skipped.
    pub fn read(
        &mut self,
        frame: Value,
        optional_child: impl Fn(&[u8]) -> Option<String>,
    ) -> Result<Read, String> {
        if frame["type"] != "rpc_chunk" {
            return if self.pending.is_some() {
                Err("OMP sent a frame before its chunk sequence ended.".into())
            } else {
                Ok(Read::Frame(frame))
            };
        }
        let chunk: Chunk = serde_json::from_value(frame)
            .map_err(|error| format!("Invalid OMP chunk header: {error}"))?;
        if chunk.chunk_id.is_empty()
            || chunk.chunk_id.len() > MAX_CHUNK_ID_BYTES
            || chunk.byte_length == 0
            || chunk.byte_length > self.limits.frame
            || chunk.count > self.limits.frame.div_ceil(self.limits.chunk)
            || chunk.index >= chunk.count
        {
            return Err("OMP chunked frame exceeds protocol limits.".into());
        }
        let sequence = if let Some(sequence) = &mut self.pending {
            if chunk.chunk_id != sequence.id
                || chunk.index != sequence.next
                || chunk.count != sequence.count
                || chunk.byte_length != sequence.bytes
            {
                return Err("Out-of-order OMP chunked frame.".into());
            }
            if sequence.skip_child.is_some() {
                sequence.buffer.clear();
            }
            let limit = (sequence.bytes - sequence.received).min(self.limits.chunk);
            sequence.received += decode(&chunk.data, limit, &mut sequence.buffer)?;
            sequence.next += 1;
            sequence
        } else {
            if chunk.index != 0 {
                return Err("Out-of-order OMP chunked frame.".into());
            }
            let mut buffer = Vec::new();
            let received = decode(
                &chunk.data,
                chunk.byte_length.min(self.limits.chunk),
                &mut buffer,
            )?;
            let skip_child = if chunk.byte_length > self.limits.child_history {
                optional_child(&buffer)
            } else {
                None
            };
            if skip_child.is_none() {
                // Base64's conservative decoded-size estimate allows two
                // bytes of spare capacity for the last padded chunk.
                buffer
                    .try_reserve_exact(chunk.byte_length + 2 - buffer.len())
                    .map_err(|error| format!("Cannot assemble OMP frame: {error}"))?;
            }
            self.pending.insert(Sequence {
                id: chunk.chunk_id,
                next: 1,
                count: chunk.count,
                bytes: chunk.byte_length,
                received,
                buffer,
                skip_child,
            })
        };
        if sequence.next < chunk.count {
            return Ok(Read::Pending);
        }
        let sequence = self.pending.take().expect("the last chunk has a sequence");
        if sequence.received != sequence.bytes {
            return Err("OMP chunked frame does not match its declared size.".into());
        }
        let skip_child = sequence.skip_child.or_else(|| {
            // A compatible producer can split its header across chunks.
            if sequence.bytes > self.limits.child_history {
                optional_child(&sequence.buffer[..sequence.bytes.min(self.limits.chunk)])
            } else {
                None
            }
        });
        if let Some(id) = skip_child {
            return Ok(Read::SkippedChild(id));
        }
        let frame: Value = serde_json::from_slice(&sequence.buffer).map_err(|e| e.to_string())?;
        if frame["type"] == "rpc_chunk" {
            return Err("OMP sent a nested chunked frame.".into());
        }
        Ok(Read::Frame(frame))
    }
}

fn decode(data: &str, limit: usize, buffer: &mut Vec<u8>) -> Result<usize, String> {
    if data.is_empty() || data.len() > limit.div_ceil(3) * 4 {
        return Err("OMP chunk exceeds its payload limit.".into());
    }
    let start = buffer.len();
    STANDARD
        .decode_vec(data, buffer)
        .map_err(|e| e.to_string())?;
    let actual = buffer.len() - start;
    if actual > limit {
        return Err("OMP chunk exceeds its payload limit.".into());
    }
    Ok(actual)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn first_chunk() -> Value {
        json!({
            "type": "rpc_chunk", "chunkId": "rpc-1", "index": 0,
            "count": 2, "byteLength": 8, "data": STANDARD.encode(b"abcd"),
        })
    }

    #[test]
    fn a_frame_in_progress_owns_the_sequence_until_its_last_chunk() {
        for interruption in [
            json!({"type": "ready"}),
            json!({
                "type": "rpc_chunk", "chunkId": "rpc-2", "index": 0,
                "count": 2, "byteLength": 8, "data": STANDARD.encode(b"abcd"),
            }),
        ] {
            let mut reader = Reader::with_limits(16, 4, 4);
            assert!(matches!(
                reader.read(first_chunk(), |_| None),
                Ok(Read::Pending)
            ));
            assert!(reader.read(interruption, |_| None).is_err());
        }
    }

    #[test]
    fn a_skipped_body_still_requires_all_its_declared_bytes() {
        let mut reader = Reader::with_limits(16, 4, 4);
        assert!(matches!(
            reader.read(first_chunk(), |_| Some("child-request".into())),
            Ok(Read::Pending)
        ));
        let short = json!({
            "type": "rpc_chunk", "chunkId": "rpc-1", "index": 1,
            "count": 2, "byteLength": 8, "data": STANDARD.encode(b"abc"),
        });
        assert!(reader.read(short, |_| None).is_err());
    }

    #[test]
    fn a_logical_frame_accepts_chunks_of_different_lengths() {
        let mut reader = Reader::with_limits(32, 8, 32);
        let frame = br#"{"a":0}"#;
        let parts = [&frame[..2], &frame[2..]];
        for (index, part) in parts.iter().enumerate() {
            let chunk = json!({
                "type": "rpc_chunk", "chunkId": "rpc-1", "index": index,
                "count": parts.len(), "byteLength": frame.len(), "data": STANDARD.encode(part),
            });
            let read = reader.read(chunk, |_| None).unwrap();
            match read {
                Read::Pending => assert_eq!(index, 0),
                Read::Frame(value) => {
                    assert_eq!(index, 1);
                    assert_eq!(value, json!({"a": 0}));
                }
                Read::SkippedChild(_) => panic!("a required frame was skipped"),
            }
        }
    }
}
