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
    /// How many bytes to begin with of what isn't left here, the newest
    /// first, for a chat that opens at its end over a slow link. The rest is
    /// read once it is shown; see [`ClientHandle::is_partial`]. Everything is
    /// sent at once without a number, and by a daemon that predates this.
    pub newest: Option<usize>,
}

impl From<Session> for Reconnect {
    fn from(session: Session) -> Self {
        Self {
            session,
            held: None,
            newest: None,
        }
    }
}

/// An attachment that was asked for without the messages in `held`, or with
/// only the `newest` of the others.
pub(super) struct Reattachment {
    session: Session,
    held: Arc<Snapshot>,
    newest: Option<usize>,
    /// Where those belong in what is sent, once the daemon has said so.
    places: Option<Places>,
}

impl Reattachment {
    /// Asks for what `request` does without sending what is here already, or
    /// is to come later. It isn't possible for anything but an attachment, nor
    /// with a daemon that predates this.
    pub(super) fn instead_of(
        request: &ClientRequest,
        held: Option<Arc<Snapshot>>,
        newest: Option<usize>,
        capabilities: Capabilities,
    ) -> Option<Self> {
        let ClientRequest::ChatAttach { session } = request else {
            return None;
        };
        let held = held.filter(|held| !held.items.is_empty());
        if held.is_none() && newest.is_none() || !capabilities.contains(ChatReattach::CAPABILITY) {
            return None;
        }
        Some(Self {
            session: session.clone(),
            held: held.unwrap_or_default(),
            newest,
            places: None,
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
                held: Held::of(&self.held, self.newest, protocol),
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
        let ChatReattachReply(places) =
            ipc::decoding_from(PROTOCOL_VERSION, || reply.decode_payload())?;
        self.places = Some(places);
        Ok(true)
    }

    /// Puts the messages held back into what was sent. Returns whether they
    /// have their places there.
    pub(super) fn complete(&self, sent: &mut Snapshot) -> bool {
        self.places
            .as_ref()
            .is_some_and(|places| places.put_back(sent, &self.held).is_ok())
    }

    /// Whether what was sent is only the newest of what isn't here.
    pub(super) fn is_partial(&self) -> bool {
        self.places.as_ref().is_some_and(|places| places.incomplete)
    }

    /// The request for all of the conversation.
    pub(super) fn plainly(self) -> ClientRequest {
        ClientRequest::ChatAttach {
            session: self.session,
        }
    }
}
