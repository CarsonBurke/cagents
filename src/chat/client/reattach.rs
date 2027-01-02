//! Attaching to a conversation of which an earlier connection left messages
//! here, so that only those the client lacks are sent.
use super::*;
use crate::chat::held::{Held, Places};
use ipc::named::{ChatReattach, ChatReattachReply, Frame, NamedEnvelope};

/// A conversation to connect to, and what is left here of it.
#[derive(Clone)]
pub struct Reconnect {
    pub session: Session,
    /// As last received. Whatever has changed since is sent.
    pub held: Option<Arc<Snapshot>>,
}

impl From<Session> for Reconnect {
    fn from(session: Session) -> Self {
        Self {
            session,
            held: None,
        }
    }
}

/// An attachment that was asked for without the messages in `held`.
pub(super) struct Reattachment {
    session: Session,
    held: Arc<Snapshot>,
    /// Where those belong in what is sent, once the daemon has said so.
    places: Option<Places>,
    /// Whether the daemon's reply could not be decoded.
    decode_failed: bool,
}

impl Reattachment {
    /// Asks for what `request` does without sending what is here already. It
    /// isn't possible for anything but an attachment, nor with a daemon that
    /// predates this.
    pub(super) fn instead_of(
        request: &ClientRequest,
        held: Option<Arc<Snapshot>>,
        capabilities: Capabilities,
    ) -> Option<Self> {
        let ClientRequest::ChatAttach { session } = request else {
            return None;
        };
        if !capabilities.contains(ChatReattach::CAPABILITY) {
            return None;
        }
        Some(Self {
            session: session.clone(),
            held: held.filter(|held| !held.items.is_empty())?,
            places: None,
            decode_failed: false,
        })
    }

    pub(super) fn request(
        &self,
        protocol: u16,
        request_id: u64,
        proof: &HostSessionProof,
    ) -> Result<NamedEnvelope, ipc::FrameError> {
        NamedEnvelope::new(
            protocol,
            request_id,
            proof.clone(),
            ChatReattach::CAPABILITY,
            ChatReattach {
                session: self.session.clone(),
                held: Held::of(&self.held, protocol),
            },
        )
    }

    /// Whether `frame` is the reply to [`Self::request`], which the
    /// conversation follows.
    pub(super) fn hears(
        &mut self,
        frame: &Frame<ServerEnvelope>,
        protocol: u16,
        request_id: u64,
        proof: &HostSessionProof,
    ) -> Result<bool, ipc::FrameError> {
        let Frame::Named(reply) = frame else {
            return Ok(false);
        };
        if reply.capability() != Some(ChatReattach::CAPABILITY)
            || reply.request_id != request_id
            || reply.version != protocol
            || reply.proof != *proof
        {
            return Ok(false);
        }
        // A payload reads the same whatever protocol the connection speaks.
        match ipc::decoding_from(PROTOCOL_VERSION, || reply.decode_payload()) {
            Ok(ChatReattachReply(places)) => {
                self.places = Some(places);
                Ok(true)
            }
            Err(error) => {
                self.decode_failed = true;
                Err(error)
            }
        }
    }

    pub(super) fn decode_failed(&self) -> bool {
        self.decode_failed
    }

    /// Puts the messages held back into what was sent. Returns whether they
    /// have their places there.
    pub(super) fn complete(&self, sent: &mut Snapshot) -> bool {
        self.places
            .as_ref()
            .is_some_and(|places| places.put_back(sent, &self.held).is_ok())
    }
}
