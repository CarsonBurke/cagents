//! Capability-gated requests use the ordinary frame bounds and correlation.
//! Their wire names and payloads are independent of postcard enum positions.

use std::io::Read;

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::{
    FrameError, MAX_FRAME_BYTES, ServerEnvelope, capabilities::Capability, read_frame_decoding,
};
use crate::model::{CardId, HostSessionProof, TerminalId};

/// Connects a capability's stable name to both ends of its wire contract.
pub trait Operation: Serialize + DeserializeOwned {
    const CAPABILITY: Capability;
    type Reply: Serialize + DeserializeOwned;
}

#[derive(Serialize, Deserialize)]
pub struct WorkspaceSequence;

#[derive(Serialize, Deserialize)]
pub struct WorkspaceSequenceReply {
    pub identity: uuid::Uuid,
    pub sequence: u64,
}

impl Operation for WorkspaceSequence {
    const CAPABILITY: Capability = Capability::WorkspaceSequenceNamed;
    type Reply = WorkspaceSequenceReply;
}

#[derive(Serialize, Deserialize)]
pub struct PrepareTerminalTranscript {
    pub terminal: TerminalId,
    /// Applies the path during completion of this reservation on the same
    /// connection. An ordinary spawn puts the returned path in its session.
    pub pending_pane: Option<CardId>,
}

impl Operation for PrepareTerminalTranscript {
    const CAPABILITY: Capability = Capability::PrepareTerminalTranscript;
    type Reply = Option<std::path::PathBuf>;
}

/// A valid legacy envelope starts with a positive postcard protocol number.
/// Zero is reserved for this separate, capability-gated envelope.
const MARKER: u8 = 0;

#[derive(Serialize, Deserialize)]
pub struct NamedEnvelope {
    pub version: u16,
    pub request_id: u64,
    pub proof: HostSessionProof,
    name: String,
    payload: Vec<u8>,
}

impl std::fmt::Debug for NamedEnvelope {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NamedEnvelope")
            .field("version", &self.version)
            .field("request_id", &self.request_id)
            .field("payload_bytes", &self.payload.len())
            .finish_non_exhaustive()
    }
}

impl NamedEnvelope {
    pub fn new(
        version: u16,
        request_id: u64,
        proof: HostSessionProof,
        capability: Capability,
        payload: impl Serialize,
    ) -> Result<Self, FrameError> {
        Ok(Self {
            version,
            request_id,
            proof,
            name: capability.name().to_owned(),
            payload: postcard::to_stdvec(&payload)?,
        })
    }

    pub fn wire(&self) -> impl Serialize {
        (MARKER, self)
    }

    pub fn capability(&self) -> Option<Capability> {
        Capability::from_name(&self.name)
    }

    pub fn decode_payload<T: DeserializeOwned>(&self) -> Result<T, FrameError> {
        Ok(exact(&self.payload)?)
    }
}

pub enum Frame<T> {
    Baseline(T),
    Named(NamedEnvelope),
}

impl<T: DeserializeOwned> Frame<T> {
    pub fn decode(bytes: &[u8]) -> Result<Self, FrameError> {
        match bytes.strip_prefix(&[MARKER]) {
            Some(named) => Ok(Self::Named(exact(named)?)),
            None => Ok(Self::Baseline(postcard::from_bytes(bytes)?)),
        }
    }
}

fn exact<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, postcard::Error> {
    let (value, remaining) = postcard::take_from_bytes(bytes)?;
    if remaining.is_empty() {
        Ok(value)
    } else {
        Err(postcard::Error::DeserializeBadEncoding)
    }
}

pub(crate) fn read_response(
    reader: &mut impl Read,
) -> Result<Option<Frame<ServerEnvelope>>, FrameError> {
    read_frame_decoding(reader, MAX_FRAME_BYTES, Frame::decode)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal_ipc::{ClientEnvelope, write_frame};
    use std::fmt::Write as _;

    #[test]
    fn terminal_prepare_transcript_frames_match_the_recording() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/wire-formats/capabilities/terminal.prepare_transcript.v1.json"
        ))
        .unwrap();
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let feature = PrepareTerminalTranscript::CAPABILITY;
        assert_eq!(fixture["feature"], feature.name());
        let terminal = TerminalId::from_uuid(uuid::Uuid::from_u128(1));
        let pane = CardId::from_uuid(uuid::Uuid::from_u128(2));
        let path = Some(std::path::PathBuf::from(format!(
            "/device/data/transcripts/{terminal}.log"
        )));
        let request = NamedEnvelope::new(
            283,
            41,
            proof.clone(),
            feature,
            PrepareTerminalTranscript {
                terminal,
                pending_pane: Some(pane),
            },
        )
        .unwrap();
        let response = NamedEnvelope::new(283, 41, proof, feature, path.clone()).unwrap();
        for (key, envelope) in [("request", &request), ("response", &response)] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            let mut hex = String::new();
            for byte in bytes {
                write!(hex, "{byte:02x}").unwrap();
            }
            assert_eq!(hex, fixture[key].as_str().unwrap());
        }
        let decoded: <PrepareTerminalTranscript as Operation>::Reply =
            response.decode_payload().unwrap();
        assert_eq!(decoded, path);
    }

    #[test]
    fn workspace_sequence_named_frames_match_the_recording() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/wire-formats/capabilities/workspace.sequence.named.v1.json"
        ))
        .unwrap();
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let feature = WorkspaceSequence::CAPABILITY;
        assert_eq!(fixture["feature"], feature.name());
        // The fixture fixes the header at the baseline where this feature
        // was introduced, even after future protocol changes.
        let version = 283;
        let request =
            NamedEnvelope::new(version, 41, proof.clone(), feature, WorkspaceSequence).unwrap();
        let identity = uuid::Uuid::from_u128(0x000102030405060708090a0b0c0d0e0f);
        let response = NamedEnvelope::new(
            version,
            41,
            proof.clone(),
            feature,
            WorkspaceSequenceReply {
                identity,
                sequence: 12,
            },
        )
        .unwrap();

        for (name, envelope) in [("request", &request), ("response", &response)] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            let mut hex = String::new();
            for byte in &bytes {
                write!(hex, "{byte:02x}").unwrap();
            }
            assert_eq!(hex, fixture[name].as_str().unwrap());
            let Frame::<ClientEnvelope>::Named(decoded) = Frame::decode(&bytes[4..]).unwrap()
            else {
                panic!("expected a named frame");
            };
            assert_eq!(decoded.capability(), Some(feature));
            assert_eq!(decoded.proof, proof);
            assert_eq!(decoded.request_id, 41);
        }
        let mut frame = Vec::new();
        write_frame(&mut frame, &response.wire()).unwrap();
        let Frame::Named(decoded) = read_response(&mut frame.as_slice()).unwrap().unwrap() else {
            panic!("expected a named response");
        };
        let reply: <WorkspaceSequence as Operation>::Reply = decoded.decode_payload().unwrap();
        assert_eq!((reply.identity, reply.sequence), (identity, 12));
    }
}
