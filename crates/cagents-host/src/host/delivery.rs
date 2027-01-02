use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    io,
    sync::{Arc, Condvar, Mutex, OnceLock},
    time::Instant,
};

use crate::{
    model::{HostSessionProof, TerminalId},
    terminal_ipc::{
        EncodedFrame, FrameCodec, FrameError, PROTOCOL_VERSION, ProtocolError, ProtocolErrorCode,
        ServerEnvelope, ServerEnvelopeRef, ServerMessage, ServerResponse, capabilities::Trailer,
        named::NamedEnvelope,
    },
};

use super::{client::older_clients::OlderClient, state::ClientId};

pub(crate) const DEFAULT_CLIENT_QUEUE_CAPACITY: usize = 512;
/// Native transcript and Work board pages can be several MiB. They share
/// two queued page credits, preserving the existing single-read-credit bound
/// rather than letting the ordinary small-message count retain gigabytes.
const MAX_QUEUED_BULK_PAGES: usize = 2;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DeliveryError {
    Closed,
    Full,
}

/// One publication shared by the queues that receive the same unsolicited message.
#[derive(Debug)]
struct Publication {
    message: ServerMessage,
    // Encode only once a current client dequeues this publication. A dropped or
    // coalesced edge needs no bytes, and encoding never holds a delivery lock.
    frame: OnceLock<Result<EncodedFrame, FrameError>>,
}

#[allow(clippy::large_enum_variant)] // Direct messages need no extra allocation.
#[derive(Debug)]
enum Payload {
    Direct(ServerMessage),
    Shared(Arc<Publication>),
}

/// One queued reply or notification, using a borrowed envelope on the wire.
#[derive(Debug)]
pub(crate) struct Outbound {
    version: u16,
    request_id: Option<u64>,
    proof: Arc<HostSessionProof>,
    payload: Payload,
    encoded_response: Option<Vec<u8>>,
    encoding: Encoding,
    flushed: Option<crossbeam_channel::Sender<bool>>,
}

#[derive(Debug)]
enum Encoding {
    Baseline,
    Hello(Trailer),
    Named(Box<NamedEnvelope>),
}

/// Delivers one identical notification to every live watcher in `watchers`
/// except `except`, sharing a single serialized frame across fan-out
/// recipients and pruning closed or full queues.
pub(super) fn publish_retaining<K: Ord>(
    proof: &Arc<HostSessionProof>,
    watchers: &mut BTreeMap<K, std::sync::Weak<DeliveryQueue>>,
    except: Option<&K>,
    message: impl FnOnce() -> ServerMessage,
) {
    let mut live: Vec<Arc<DeliveryQueue>> = Vec::with_capacity(watchers.len());
    watchers.retain(|key, delivery| {
        if except == Some(key) {
            return true;
        }
        let Some(queue) = delivery.upgrade() else {
            return false;
        };
        live.push(queue);
        true
    });
    if live.is_empty() {
        return;
    }
    let message = message();
    let failed_queues: Vec<*const DeliveryQueue> = if live.len() == 1 {
        let queue = live.pop().expect("len == 1");
        if queue.push(Outbound::broadcast(proof, message)).is_ok() {
            Vec::new()
        } else {
            vec![Arc::as_ptr(&queue)]
        }
    } else {
        let publication = Arc::new(Publication {
            message,
            frame: OnceLock::new(),
        });
        let mut failed = Vec::new();
        for queue in live {
            if queue
                .push(Outbound::notification(
                    proof,
                    Payload::Shared(Arc::clone(&publication)),
                ))
                .is_err()
            {
                failed.push(Arc::as_ptr(&queue));
            }
        }
        failed
    };
    if !failed_queues.is_empty() {
        watchers.retain(|key, delivery| {
            if except == Some(key) {
                return true;
            }
            !failed_queues.contains(&delivery.as_ptr())
        });
    }
}

/// Delivers one identical notification to its recipients. Only a fan-out
/// needs shared storage; the single-writer path can reuse its codec buffer.
pub(super) fn publish<'a>(
    proof: &Arc<HostSessionProof>,
    mut deliveries: impl Iterator<Item = &'a DeliveryQueue>,
    message: impl FnOnce() -> ServerMessage,
) {
    let Some(first) = deliveries.next() else {
        return;
    };
    let message = message();
    let Some(second) = deliveries.next() else {
        let _ = first.push(Outbound::broadcast(proof, message));
        return;
    };
    let publication = Arc::new(Publication {
        message,
        frame: OnceLock::new(),
    });
    for delivery in [first, second].into_iter().chain(deliveries) {
        let _ = delivery.push(Outbound::notification(
            proof,
            Payload::Shared(Arc::clone(&publication)),
        ));
    }
}

impl Outbound {
    /// An unsolicited daemon-to-client message that shares `proof`.
    pub(crate) fn broadcast(proof: &Arc<HostSessionProof>, message: ServerMessage) -> Self {
        Self::notification(proof, Payload::Direct(message))
    }

    fn notification(proof: &Arc<HostSessionProof>, payload: Payload) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            request_id: None,
            proof: Arc::clone(proof),
            payload,
            encoded_response: None,
            encoding: Encoding::Baseline,
            flushed: None,
        }
    }

    fn message(&self) -> &ServerMessage {
        match &self.payload {
            Payload::Direct(message) => message,
            Payload::Shared(publication) => &publication.message,
        }
    }

    #[cfg(test)]
    pub(crate) fn into_message(self) -> ServerMessage {
        match self.payload {
            Payload::Direct(message) => message,
            Payload::Shared(publication) => match Arc::try_unwrap(publication) {
                Ok(publication) => publication.message,
                Err(shared) => shared.message.clone(),
            },
        }
    }

    /// This message as `client` receives it: in its envelope version, with a
    /// reply it cannot decode replaced by a refusal. A notification it cannot
    /// decode is withheld. The reply to a named request reads the same in every
    /// protocol, and answers in the version it was asked in.
    fn for_older(mut self, client: OlderClient) -> Option<Self> {
        if let Encoding::Named(reply) = &self.encoding {
            debug_assert_eq!(reply.version, client.protocol);
            return Some(self);
        }
        // Older peers must be checked against the actual response variant.
        // Only this upgrade compatibility path needs to decode a relay payload.
        if let Some(bytes) = self.encoded_response.take() {
            self.payload = Payload::Direct(match postcard::from_bytes(&bytes) {
                Ok(response) => ServerMessage::Response { response },
                Err(_) => {
                    if let Some(flushed) = self.flushed.take() {
                        let _ = flushed.send(false);
                    }
                    ServerMessage::Error(client.refusal())
                }
            });
        }
        if let Payload::Direct(ServerMessage::Response { response }) = &mut self.payload {
            client.leave_out_unknown_providers(response);
        } else if let Some(edge) = client.restate_edge(self.message()) {
            self.payload = Payload::Direct(edge);
        }
        if !client.admits_message(self.message()) {
            self.request_id?;
            tracing::debug!(
                protocol = client.protocol,
                "refusing a reply an older protocol client cannot decode"
            );
            if let Some(flushed) = self.flushed.take() {
                let _ = flushed.send(false);
            }
            self.payload = Payload::Direct(ServerMessage::Error(client.refusal()));
            self.encoded_response = None;
            self.encoding = Encoding::Baseline;
        }
        self.version = client.protocol;
        Some(self)
    }

    pub(crate) fn response(
        proof: &Arc<HostSessionProof>,
        request_id: u64,
        response: crate::terminal_ipc::PreparedResponse,
    ) -> Self {
        let (response, encoded_response) = match response {
            crate::terminal_ipc::PreparedResponse::Decoded(response) => (response, None),
            crate::terminal_ipc::PreparedResponse::EncodedChat { chat_id, bytes } => (
                ServerResponse::ChatSnapshot {
                    chat_id,
                    snapshot: None,
                },
                Some(bytes),
            ),
        };
        Self {
            version: PROTOCOL_VERSION,
            request_id: Some(request_id),
            proof: Arc::clone(proof),
            payload: Payload::Direct(ServerMessage::Response { response }),
            encoded_response,
            encoding: Encoding::Baseline,
            flushed: None,
        }
    }

    pub(crate) fn error(
        proof: &Arc<HostSessionProof>,
        request_id: u64,
        error: ProtocolError,
    ) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            request_id: Some(request_id),
            proof: Arc::clone(proof),
            payload: Payload::Direct(ServerMessage::Error(error)),
            encoded_response: None,
            encoding: Encoding::Baseline,
            flushed: None,
        }
    }

    pub(crate) fn with_hello(mut self, answer: Option<Trailer>) -> Self {
        if let Some(answer) = answer {
            self.encoding = Encoding::Hello(answer);
        }
        self
    }

    pub(crate) fn with_flush_notify(mut self, flushed: crossbeam_channel::Sender<bool>) -> Self {
        self.flushed = Some(flushed);
        self
    }

    pub(crate) fn notify_flushed(self, ok: bool) {
        if let Some(flushed) = self.flushed {
            let _ = flushed.send(ok);
        }
    }

    pub(crate) fn named(proof: &Arc<HostSessionProof>, reply: NamedEnvelope) -> Self {
        Self {
            version: reply.version,
            request_id: Some(reply.request_id),
            proof: Arc::clone(proof),
            // The queue only uses this to classify the reply as non-bulk.
            // Encoding::Named supplies the complete wire frame.
            payload: Payload::Direct(ServerMessage::Response {
                response: ServerResponse::Accepted,
            }),
            encoded_response: None,
            encoding: Encoding::Named(Box::new(reply)),
            flushed: None,
        }
    }

    pub(crate) fn write(
        &self,
        codec: &mut FrameCodec,
        writer: &mut impl io::Write,
    ) -> Result<(), String> {
        let result = if let Encoding::Hello(trailer) = self.encoding {
            codec.write(writer, &trailer.with_frame(self.wire()))
        } else if let Encoding::Named(reply) = &self.encoding {
            codec.write(writer, &reply.wire())
        } else if let Payload::Shared(publication) = &self.payload
            && self.version == PROTOCOL_VERSION
        {
            match publication
                .frame
                .get_or_init(|| EncodedFrame::new(&self.wire()))
            {
                Ok(frame) => codec.write_preframed(writer, frame),
                Err(error) => return self.write_large_address_map(codec, writer, error),
            }
        } else if let Some(response) = &self.encoded_response {
            codec.write_encoded_response(
                writer,
                self.version,
                self.request_id,
                &self.proof,
                response,
            )
        } else {
            codec.write(writer, &self.wire())
        };
        match result {
            Ok(()) => Ok(()),
            Err(error) => self.write_large_address_map(codec, writer, &error),
        }
    }

    /// Clients accumulate addresses across messages. Keep a full snapshot in
    /// the queue and split it at the socket only when its frame would overflow.
    fn write_large_address_map(
        &self,
        codec: &mut FrameCodec,
        writer: &mut impl io::Write,
        error: &FrameError,
    ) -> Result<(), String> {
        let (
            FrameError::InvalidLength { maximum, .. },
            ServerMessage::ChatAgentAddresses { chat_id, addresses },
        ) = (error, self.message())
        else {
            return Err(write_failure(error));
        };

        use postcard::experimental::serialized_size;
        let message = |addresses| ServerMessage::ChatAgentAddresses {
            chat_id: *chat_id,
            addresses,
        };
        let empty = ServerEnvelopeRef {
            message: &message(Vec::new()),
            ..self.wire()
        };
        // Each frame replaces the empty vector length and appends its entries.
        let overhead = serialized_size(&empty).expect("serializable address envelope") - 1;
        let capacity = maximum.saturating_sub(overhead);
        let mut write_batch = |batch| {
            codec
                .write(
                    writer,
                    &ServerEnvelopeRef {
                        message: &message(batch),
                        ..self.wire()
                    },
                )
                .map_err(|error| write_failure(&error))
        };
        let mut batch = Vec::new();
        let mut bytes = 0;
        for address in addresses {
            let size = serialized_size(address).expect("serializable agent address");
            if size >= capacity {
                tracing::warn!(%chat_id, "Provider agent address exceeds IPC frame capacity");
                continue;
            }
            let count = serialized_size(&(batch.len() + 1)).expect("serializable address count");
            if bytes + size + count > capacity {
                write_batch(std::mem::take(&mut batch))?;
                bytes = 0;
            }
            batch.push(address.clone());
            bytes += size;
        }
        if !batch.is_empty() {
            write_batch(batch)?;
        }
        Ok(())
    }

    pub(crate) fn wire(&self) -> ServerEnvelopeRef<'_> {
        ServerEnvelopeRef {
            version: self.version,
            request_id: self.request_id,
            proof: &self.proof,
            message: self.message(),
        }
    }
}

impl From<ServerEnvelope> for Outbound {
    fn from(value: ServerEnvelope) -> Self {
        Self {
            version: value.version,
            request_id: value.request_id,
            proof: Arc::new(value.proof),
            payload: Payload::Direct(value.message),
            encoded_response: None,
            encoding: Encoding::Baseline,
            flushed: None,
        }
    }
}

/// Why a frame never reached the client, in the words the daemon log uses.
fn write_failure(error: &FrameError) -> String {
    match error {
        FrameError::Io(error)
            if matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ) =>
        {
            "the client socket could not be written within its send timeout".to_owned()
        }
        FrameError::Io(error)
            if matches!(
                error.kind(),
                io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
            ) =>
        {
            "the client closed its connection".to_owned()
        }
        error => format!("a frame could not be written to the client: {error}"),
    }
}

/// Replaceable state sharing one pending slot, by session or for the whole board.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum SlotKey {
    Redraw(TerminalId),
    ChatChanged(TerminalId),
    ChatActivity(TerminalId),
    Bell(TerminalId),
    WorkBoard,
    CandidatesChanged,
    DeviceStats,
    Mobile(crate::terminal_ipc::MobileWatch),
}

fn coalescible(message: &ServerMessage) -> Option<SlotKey> {
    match message {
        ServerMessage::Redraw { terminal_id, .. } => Some(SlotKey::Redraw(*terminal_id)),
        ServerMessage::ChatChanged { chat_id } => Some(SlotKey::ChatChanged(*chat_id)),
        ServerMessage::ChatActivity { chat_id, .. } => Some(SlotKey::ChatActivity(*chat_id)),
        ServerMessage::Event {
            terminal_id,
            event: crate::terminal_ipc::WireTerminalEvent::Bell,
            ..
        } => Some(SlotKey::Bell(*terminal_id)),
        ServerMessage::WorkBoard { .. } => Some(SlotKey::WorkBoard),
        ServerMessage::CandidatesChanged => Some(SlotKey::CandidatesChanged),
        ServerMessage::DeviceStats { .. } => Some(SlotKey::DeviceStats),
        ServerMessage::MobileChanged { topic } => Some(SlotKey::Mobile(*topic)),
        _ => None,
    }
}

/// Whether this response consumes the existing shared bulk-page credit.
fn bulk_page(message: &ServerMessage) -> bool {
    matches!(
        message,
        ServerMessage::Response {
            response: ServerResponse::ChatAttached { .. }
                | ServerResponse::ChatSnapshot { .. }
                | ServerResponse::ChatUpdate { .. }
                | ServerResponse::ChatListed { .. }
                | ServerResponse::ChatListedPage(_)
                | ServerResponse::ChatClosed { .. }
                | ServerResponse::ChatTerminal { .. }
                | ServerResponse::ChatFileChanges { .. }
                | ServerResponse::ChatFileChangePatches { .. }
                | ServerResponse::ChatTextCopy { .. }
                | ServerResponse::ChatResumePreparedWithQueue {
                    queued: Some(_),
                    ..
                }
                | ServerResponse::ChatExitedQueuePage { .. }
                | ServerResponse::ChatExitedQueue {
                    queued: Some(_),
                    ..
                }
                | ServerResponse::Work(
                    crate::work::Response::Board(_) | crate::work::Response::Watching { .. }
                )
        }
    )
}

#[derive(Debug, Default)]
struct Pending {
    messages: VecDeque<Outbound>,
    /// Absolute position of the newest coalescible message of each kind,
    /// measured from the start of this queue's lifetime.
    slots: BTreeMap<SlotKey, u64>,
    popped: u64,
    bulk_pages: usize,
}

impl Pending {
    /// The queue index of the newest coalescible message for `key`, if it is
    /// still queued.
    fn slot(&mut self, key: SlotKey) -> Option<usize> {
        let position = *self.slots.get(&key)?;
        let index = position
            .checked_sub(self.popped)
            .and_then(|index| usize::try_from(index).ok())
            .filter(|index| *index < self.messages.len());
        if index.is_none() {
            self.slots.remove(&key);
        }
        index
    }

    fn enqueue(&mut self, message: Outbound) {
        if let Some(key) = coalescible(message.message()) {
            let position = self.popped + self.messages.len() as u64;
            self.slots.insert(key, position);
        }
        if bulk_page(message.message()) {
            self.bulk_pages += 1;
        }
        self.messages.push_back(message);
    }

    fn dequeue(&mut self) -> Option<Outbound> {
        let message = self.messages.pop_front()?;
        if let Some(key) = coalescible(message.message())
            && self.slots.get(&key) == Some(&self.popped)
        {
            self.slots.remove(&key);
        }
        if bulk_page(message.message()) {
            self.bulk_pages -= 1;
        }
        self.popped += 1;
        Some(message)
    }

    /// Updates a pending slot, or returns the message for normal admission.
    // Returning the message avoids cloning even large notification payloads.
    #[allow(clippy::result_large_err)]
    fn coalesce(&mut self, message: Outbound) -> Result<(), Outbound> {
        if let Some(key) = coalescible(message.message())
            && let Some(index) = self.slot(key)
        {
            match message.message() {
                ServerMessage::Event {
                    event: crate::terminal_ipc::WireTerminalEvent::Bell,
                    ..
                } if self.messages[index].proof == message.proof => {
                    // Keep the earliest sequence and its queue position. A
                    // newer sequence here would overtake intervening exit or
                    // metadata events, which clients would then reject as old.
                    return Ok(());
                }
                ServerMessage::Redraw {
                    terminal_id,
                    generation,
                } => {
                    let existing = &mut self.messages[index];
                    if let ServerMessage::Redraw {
                        generation: queued, ..
                    } = existing.message()
                    {
                        if generation > queued {
                            existing.payload = Payload::Direct(ServerMessage::Redraw {
                                terminal_id: *terminal_id,
                                generation: *generation,
                            });
                        }
                        return Ok(());
                    }
                }
                ServerMessage::ChatChanged { .. }
                | ServerMessage::MobileChanged { .. }
                | ServerMessage::CandidatesChanged
                    if self.messages[index].proof == message.proof
                        && self.messages[index].message() == message.message() =>
                {
                    return Ok(());
                }
                ServerMessage::ChatActivity { generation, .. } => {
                    let generation = *generation;
                    let existing = &self.messages[index];
                    let same_proof = existing.proof == message.proof;
                    let queued = match existing.message() {
                        ServerMessage::ChatActivity {
                            generation: queued, ..
                        } => Some(*queued),
                        _ => None,
                    };
                    if let Some(queued) = queued
                        && same_proof
                    {
                        if generation >= queued {
                            self.messages[index] = message;
                        }
                        return Ok(());
                    }
                }
                ServerMessage::WorkBoard { revision, .. } => {
                    let existing = &self.messages[index];
                    if existing.proof == message.proof
                        && let ServerMessage::WorkBoard {
                            revision: queued, ..
                        } = existing.message()
                    {
                        // These are complete snapshots. A later board may
                        // replace an earlier publication in place, but never
                        // a correlated reply or another daemon's proof.
                        if revision >= queued {
                            self.messages[index] = message;
                        }
                        return Ok(());
                    }
                }
                // A complete reading, so a slow reader keeps only the newest.
                ServerMessage::DeviceStats { revision, .. } => {
                    let existing = &self.messages[index];
                    if existing.proof == message.proof
                        && let ServerMessage::DeviceStats {
                            revision: queued, ..
                        } = existing.message()
                    {
                        if revision >= queued {
                            self.messages[index] = message;
                        }
                        return Ok(());
                    }
                }
                _ => {}
            }
        }

        Err(message)
    }
}

#[derive(Debug, Default)]
struct HeldBroadcasts {
    terminals: BTreeSet<TerminalId>,
    /// Chat-attaching requests hold `ServerMessage::ChatSideAnswer` broadcasts
    /// until `ServerResponse::ChatAttached` and its extras are queued so
    /// attaching clients (including older UIs across upgrade) never see a side
    /// answer ahead of their attach reply.
    hold_side_answers: bool,
    /// `(chat_id, answer_id)` pairs already queued through `ReplayHold::push`
    /// (such as attach extras), skipped when releasing held live broadcasts so
    /// the same side answer is not delivered twice.
    sent_side_answers: Vec<(TerminalId, String)>,
    pending: Pending,
}

impl HeldBroadcasts {
    fn contains(&self, message: &Outbound) -> bool {
        if message.request_id.is_some() {
            return false;
        }
        let terminal = match message.message() {
            ServerMessage::Event { terminal_id, .. }
            | ServerMessage::Redraw { terminal_id, .. }
            | ServerMessage::Snapshot { terminal_id, .. }
            | ServerMessage::TerminalObserved { terminal_id, .. }
            | ServerMessage::TerminalWorker { terminal_id, .. } => terminal_id,
            ServerMessage::ChatSideAnswer { .. } => return self.hold_side_answers,
            // The peer stops reading here. Keep the notice behind any
            // frames already held for delivery.
            ServerMessage::HostShuttingDown => {
                return !self.terminals.is_empty() || !self.pending.messages.is_empty();
            }
            _ => return false,
        };
        self.terminals.contains(terminal)
    }
}

#[derive(Debug, Default)]
struct QueueState {
    ready: Pending,
    held: Option<HeldBroadcasts>,
    /// What a backpressure disconnect discarded, left for the writer to
    /// free. Pushes come from threads holding the host lock, and the
    /// discarded messages can be full terminal frames.
    discarded: VecDeque<Outbound>,
    close_after_drain: bool,
    aborted: bool,
    /// Nothing is queued any more, while the connection stays open.
    mute: bool,
    /// Requests of this connection that were read and not answered yet.
    in_hand: usize,
    /// No further request is read: another daemon takes this one's place.
    parted: bool,
    /// The client knows the name of the last word.
    knows_last_word: bool,
    /// Who says the last word once no request is in hand.
    last_word: Option<HostSessionProof>,
    /// The writer has written all it ever will.
    written: bool,
}

impl QueueState {
    /// Empties both queues, returning their messages for the caller to free
    /// once no lock is held.
    #[must_use = "the discarded messages are to be freed outside the lock"]
    fn discard(&mut self) -> VecDeque<Outbound> {
        let mut discarded = std::mem::take(&mut self.ready).messages;
        if let Some(mut held) = self.held.take() {
            discarded.append(&mut held.pending.messages);
        }
        discarded
    }

    /// Whether the client has everything, or never will.
    fn is_settled(&self) -> bool {
        self.written || self.aborted
    }

    /// Messages queued or held, which together are bounded by the capacity.
    fn backlog(&self) -> usize {
        self.ready.messages.len()
            + self
                .held
                .as_ref()
                .map_or(0, |held| held.pending.messages.len())
    }
}

/// Keeps live broadcasts behind an attach reply and its replay/extras.
#[must_use = "live broadcasts are held only while this lives"]
pub(crate) struct ReplayHold<'a> {
    queue: &'a DeliveryQueue,
}

impl ReplayHold<'_> {
    /// Queues a replay or post-attach frame ahead of the held live messages.
    pub(crate) fn push(&self, message: impl Into<Outbound>) -> Result<(), DeliveryError> {
        let message = message.into();
        let mut state = self.queue.lock();
        if state.aborted || state.close_after_drain {
            return Err(DeliveryError::Closed);
        }
        if let Some(held) = state.held.as_mut()
            && let ServerMessage::ChatSideAnswer { chat_id, answer } = message.message()
        {
            held.sent_side_answers.push((*chat_id, answer.id.clone()));
        }
        self.queue.admit(&mut state, message)
    }
}

impl Drop for ReplayHold<'_> {
    fn drop(&mut self) {
        let mut state = self.queue.lock();
        self.queue.release_hold(&mut state);
    }
}

/// A request that was read and not answered yet. While there is one, its
/// client isn't told that everything it hasn't heard of was left undone.
#[derive(Debug)]
#[must_use = "the request counts as answered once this is dropped"]
pub(crate) struct InHand(Arc<DeliveryQueue>);

impl Drop for InHand {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        state.in_hand -= 1;
        self.0.say_last_word(&mut state);
    }
}

#[derive(Debug)]
pub(crate) struct DeliveryQueue {
    client_id: ClientId,
    capacity: usize,
    state: Mutex<QueueState>,
    available: Condvar,
    settled: Condvar,
    /// Set when the client opened the connection at an older protocol that
    /// this daemon serves; every frame it is sent is then adapted to it.
    older: OnceLock<OlderClient>,
}

impl DeliveryQueue {
    pub(crate) fn new(client_id: ClientId, capacity: usize) -> Self {
        Self {
            client_id,
            capacity: capacity.max(1),
            state: Mutex::new(QueueState::default()),
            available: Condvar::new(),
            settled: Condvar::new(),
            older: OnceLock::new(),
        }
    }

    /// Speaks `client`'s protocol for the rest of this connection. The
    /// connection's first frame decides this. Frames are adapted as they are
    /// sent, so only one sent before that frame arrives, such as a shutdown
    /// notice, goes out in this protocol's version.
    pub(crate) fn speak_older(&self, client: OlderClient) {
        let _ = self.older.set(client);
    }

    /// The protocol this connection speaks.
    pub(crate) fn protocol(&self) -> u16 {
        self.older
            .get()
            .map_or(PROTOCOL_VERSION, |client| client.protocol)
    }

    /// Sends nothing more by itself, for a client that asks in words of any
    /// version and can't read this protocol's messages. The connection closes
    /// with the queue, as every other does.
    pub(crate) fn mute(&self) {
        self.lock().mute = true;
    }

    /// Enqueues a message without allowing a slow client to apply backpressure
    /// to a terminal worker. Redraw edges and chat activity for the same
    /// session and full Work board publications are collapsed to the newest
    /// state through `slots`. Bells keep
    /// their earliest queued attention edge; other semantic events and
    /// responses remain ordered and lossless until the bounded queue
    /// disconnects the client.
    ///
    /// A disconnection is reported on the wire: the queue is replaced by a
    /// single retryable [`ProtocolErrorCode::QueueFull`] frame and closed after
    /// draining it, so the peer can tell "I fell behind" from "the daemon
    /// died" instead of observing a bare EOF. The discarded messages, and the
    /// one refused, are freed by the writer's next [`Self::pop`], not here:
    /// callers push while holding the host lock.
    pub(crate) fn push(&self, message: impl Into<Outbound>) -> Result<(), DeliveryError> {
        let message = message.into();
        let mut state = self.lock();
        if state.aborted || state.close_after_drain || state.mute {
            return Err(DeliveryError::Closed);
        }
        let backlog = state.backlog();
        if let Some(held) = state.held.as_mut().filter(|held| held.contains(&message)) {
            let message = match held.pending.coalesce(message) {
                Ok(()) => return Ok(()),
                Err(message) => message,
            };
            if backlog >= self.capacity {
                return Err(self.overflow(&mut state, message));
            }
            held.pending.enqueue(message);
            return Ok(());
        }
        self.admit(&mut state, message)
    }

    /// Opens a replay scope on the connection. Until the admitted attach
    /// selects a terminal, all broadcasts continue to the writer.
    pub(crate) fn replay_hold(&self) -> ReplayHold<'_> {
        let mut state = self.lock();
        debug_assert!(state.held.is_none(), "one replay per connection");
        if !state.aborted && !state.close_after_drain {
            state.held = Some(HeldBroadcasts::default());
        }
        ReplayHold { queue: self }
    }

    /// Opens a hold scope for a chat-attaching request, keeping unsolicited
    /// `ServerMessage::ChatSideAnswer` broadcasts behind `ChatAttached` and
    /// its post-attach extras.
    pub(crate) fn chat_attach_hold(&self) -> ReplayHold<'_> {
        let mut state = self.lock();
        debug_assert!(state.held.is_none(), "one replay per connection");
        if !state.aborted && !state.close_after_drain {
            state.held = Some(HeldBroadcasts {
                hold_side_answers: true,
                ..HeldBroadcasts::default()
            });
        }
        ReplayHold { queue: self }
    }

    /// Called under the host lock with attachment, before its replay cut
    /// becomes visible to publishers. Multiple terminals may share a reply.
    pub(crate) fn hold_terminal(&self, terminal: TerminalId) {
        if let Some(held) = self.lock().held.as_mut() {
            held.terminals.insert(terminal);
        }
    }

    fn release_hold(&self, state: &mut QueueState) {
        if let Some(held) = state.held.take() {
            // These messages already consumed their queue capacity. Append
            // them without merging into slots ahead of the replay, skipping
            // any side answer already sent in the attach extras.
            for message in held.pending.messages {
                if let ServerMessage::ChatSideAnswer { chat_id, answer } = message.message()
                    && held
                        .sent_side_answers
                        .iter()
                        .any(|(sent_chat, sent_id)| sent_chat == chat_id && sent_id == &answer.id)
                {
                    continue;
                }
                state.ready.enqueue(message);
            }
            self.available.notify_one();
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, QueueState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Queues `message` in order, coalescing it or disconnecting the client
    /// when its backlog is full.
    fn admit(&self, state: &mut QueueState, message: Outbound) -> Result<(), DeliveryError> {
        let message = match state.ready.coalesce(message) {
            Ok(()) => return Ok(()),
            Err(message) => message,
        };
        let bulk_backlog =
            bulk_page(message.message()) && state.ready.bulk_pages >= MAX_QUEUED_BULK_PAGES;
        if state.backlog() >= self.capacity || bulk_backlog {
            return Err(self.overflow(state, message));
        }
        state.ready.enqueue(message);
        self.available.notify_one();
        Ok(())
    }

    /// Replaces the backlog with a retryable `QueueFull` error and closes the
    /// queue after it drains. `message`, the one refused, and the backlog are
    /// left for the writer to free.
    fn overflow(&self, state: &mut QueueState, message: Outbound) -> DeliveryError {
        let queued = state.backlog();
        tracing::warn!(
            client = self.client_id,
            queued,
            capacity = self.capacity,
            bulk_pages = state.ready.bulk_pages,
            "disconnecting a cagents daemon client that fell behind its delivery queue"
        );
        let proof = Arc::clone(&message.proof);
        let mut discarded = state.discard();
        discarded.push_back(message);
        debug_assert!(
            state.discarded.is_empty(),
            "a queue closes when it overflows, so it overflows once"
        );
        state.discarded = discarded;
        state.ready.enqueue(Outbound {
            encoded_response: None,
            encoding: Encoding::Baseline,
            version: PROTOCOL_VERSION,
            request_id: None,
            proof,
            flushed: None,
            payload: Payload::Direct(ServerMessage::Error(ProtocolError::new(
                ProtocolErrorCode::QueueFull,
                format!(
                    "the cagents daemon dropped this connection: {queued} undelivered messages \
                     reached the per-client queue limit. Reconnect to resynchronize."
                ),
                true,
            ))),
        });
        state.close_after_drain = true;
        self.available.notify_all();
        DeliveryError::Full
    }

    /// The next message to write, waiting for one. Run by the connection's
    /// writer, which holds no other lock, so it also frees what an overflow
    /// discarded.
    pub(crate) fn pop(&self) -> Option<Outbound> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if !state.discarded.is_empty() {
                let discarded = std::mem::take(&mut state.discarded);
                // Not under the queue lock either: a push waits for that.
                drop(state);
                drop(discarded);
                state = self
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                continue;
            }
            if state.aborted {
                return None;
            }
            if let Some(message) = state.ready.dequeue() {
                let Some(client) = self.older.get() else {
                    return Some(message);
                };
                // Not under the queue lock: converting may encode the whole
                // message, and a push waits for that lock. Only this writer
                // pops, so the order is kept.
                drop(state);
                if let Some(message) = message.for_older(*client) {
                    return Some(message);
                }
                state = self
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                continue;
            }
            if state.close_after_drain {
                return None;
            }
            state = self
                .available
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    /// Whether every later push is refused: the queue overflowed, was asked to
    /// close, or its writer failed.
    pub(crate) fn is_closed(&self) -> bool {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.aborted || state.close_after_drain
    }

    #[cfg(test)]
    pub(crate) fn queued(&self) -> usize {
        self.lock().backlog()
    }

    /// Takes a request in hand that was just read, or `None` if this daemon
    /// is to leave it to the next one.
    pub(crate) fn take(self: &Arc<Self>) -> Option<InHand> {
        let mut state = self.lock();
        if state.parted {
            return None;
        }
        state.in_hand += 1;
        Some(InHand(Arc::clone(self)))
    }

    /// The client offered to hear the last word by its name.
    pub(crate) fn knows_last_word(&self) {
        self.lock().knows_last_word = true;
    }

    /// Reads no further request, and closes the connection with the last word
    /// once no request is in hand. A client that hears it knows that this
    /// daemon did nothing of what it hadn't answered before.
    pub(crate) fn part(&self, proof: &HostSessionProof) {
        let mut state = self.lock();
        if state.aborted || state.close_after_drain {
            return;
        }
        state.parted = true;
        if state.mute {
            // Whoever asks in words of any version asks again when the
            // connection ends without an answer.
            state.close_after_drain = true;
            self.available.notify_all();
            return;
        }
        state.last_word = Some(proof.clone());
        self.say_last_word(&mut state);
    }

    fn say_last_word(&self, state: &mut QueueState) {
        if state.in_hand == 0
            && !state.close_after_drain
            && let Some(proof) = state.last_word.take()
        {
            let protocol = self.protocol();
            let by_name = state.knows_last_word.then_some(protocol);
            let last_word = super::parting::last_word(proof, by_name);
            state.ready.enqueue(last_word);
            state.close_after_drain = true;
            self.available.notify_all();
        }
    }

    /// The writer has written all it ever will.
    pub(crate) fn finish_writing(&self) {
        self.lock().written = true;
        self.settled.notify_all();
    }

    /// Waits until the client has everything queued for it, but only until
    /// `deadline`. Says whether it does, or never will.
    pub(crate) fn settled_by(&self, deadline: Instant) -> bool {
        self.settled
            .wait_timeout_while(
                self.lock(),
                deadline.saturating_duration_since(Instant::now()),
                |state| !state.is_settled(),
            )
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .0
            .is_settled()
    }

    pub(crate) fn close_after_drain(&self) {
        let mut state = self.lock();
        self.release_hold(&mut state);
        state.close_after_drain = true;
        self.available.notify_all();
    }

    /// Severs the connection without draining. `reason` is logged, because an
    /// abort discards queued frames and the peer only observes an EOF.
    pub(crate) fn abort(&self, reason: impl std::fmt::Display) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut discarded = std::mem::take(&mut state.discarded);
        if !state.aborted {
            tracing::warn!(
                client = self.client_id,
                queued = state.ready.messages.len(),
                %reason,
                "aborting a cagents daemon client delivery queue"
            );
        }
        state.aborted = true;
        discarded.append(&mut state.discard());
        self.available.notify_all();
        self.settled.notify_all();
        // A pop after this returns at once, so nothing is left for it to free.
        drop(state);
        drop(discarded);
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        model::{BootId, HostIncarnation, HostSessionId},
        terminal_ipc::{PROTOCOL_VERSION, ServerMessage},
    };

    use super::*;

    #[test]
    fn oversized_agent_address_maps_reach_subscribers_in_bounded_frames() {
        use crate::chat::AgentAddress;

        let chat_id = TerminalId::new();
        let proof = Arc::new(redraw(chat_id, 0).proof);
        let addresses: Vec<_> = (0..12)
            .map(|index| AgentAddress {
                address: format!("a{index:016x}"),
                subagent: format!("toolu_child_{index:04}"),
            })
            .collect();
        const FRAME_BYTES: usize = 256;
        let mut all = addresses.clone();
        all.insert(
            1,
            AgentAddress {
                address: "a".repeat(FRAME_BYTES),
                subagent: "toolu_oversized".into(),
            },
        );
        let notification = ServerMessage::ChatAgentAddresses {
            chat_id,
            addresses: all,
        };
        let queues = [DeliveryQueue::new(1, 1), DeliveryQueue::new(2, 1)];
        publish(&proof, queues.iter(), || notification.clone());
        // Check the direct path used for late attaches as well as shared
        // notification delivery.
        let direct = Outbound::broadcast(&proof, notification);
        for outbound in [direct, queues[0].pop().unwrap(), queues[1].pop().unwrap()] {
            let mut codec = FrameCodec::new(FRAME_BYTES);
            let mut wire = Vec::new();
            outbound.write(&mut codec, &mut wire).unwrap();
            let mut wire = wire.as_slice();
            let mut frames = 0;
            let mut delivered = Vec::new();
            while let Some(envelope) = codec.read::<ServerEnvelope>(&mut wire).unwrap() {
                assert_eq!(envelope.version, PROTOCOL_VERSION);
                assert_eq!(envelope.proof, *proof);
                let ServerMessage::ChatAgentAddresses {
                    chat_id: id,
                    addresses,
                } = envelope.message
                else {
                    panic!("expected an address map");
                };
                assert_eq!(id, chat_id);
                assert!(!addresses.is_empty());
                delivered.extend(addresses);
                frames += 1;
            }
            assert!(frames > 1);
            assert_eq!(delivered, addresses);
        }
    }

    #[test]
    fn current_writers_share_one_frame_and_older_writers_encode_their_version() {
        use crate::terminal_ipc::{MAX_FRAME_BYTES, read_frame, write_frame};
        let current = [DeliveryQueue::new(1, 8), DeliveryQueue::new(2, 8)];
        let older = DeliveryQueue::new(3, 8);
        older.speak_older(OlderClient::knowing(7, 7, 2));
        let id = TerminalId::new();
        let proof = Arc::new(redraw(id, 0).proof);
        let notification = ServerMessage::Event {
            terminal_id: id,
            sequence: 9,
            event: crate::terminal_ipc::WireTerminalEvent::TitleChanged {
                title: "build output".into(),
            },
        };
        publish(&proof, current.iter().chain([&older]), || {
            notification.clone()
        });
        for queue in current.iter().chain([&older]) {
            queue.close_after_drain();
        }
        let first = current[0].pop().unwrap();
        let second = current[1].pop().unwrap();
        let Payload::Shared(publication) = &first.payload else {
            panic!("current watcher did not receive the shared publication");
        };
        assert!(std::ptr::eq(first.message(), second.message()));
        assert!(publication.frame.get().is_none(), "queuing must not encode");

        let write = |outbound: &Outbound| {
            let mut bytes = Vec::new();
            outbound
                .write(&mut FrameCodec::new(MAX_FRAME_BYTES), &mut bytes)
                .unwrap();
            bytes
        };
        let old_wire = write(&older.pop().unwrap());
        assert!(
            publication.frame.get().is_none(),
            "an older write must not populate the cache"
        );
        assert_eq!(
            read_frame::<ServerEnvelope>(&mut old_wire.as_slice()).unwrap(),
            Some(ServerEnvelope {
                version: 7,
                request_id: None,
                proof: (*proof).clone(),
                message: notification.clone(),
            })
        );

        let first_wire = write(&first);
        assert!(matches!(publication.frame.get(), Some(Ok(_))));
        assert_eq!(write(&second), first_wire);
        let mut expected_wire = Vec::new();
        write_frame(
            &mut expected_wire,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: None,
                proof: (*proof).clone(),
                message: notification,
            },
        )
        .unwrap();
        assert_eq!(first_wire, expected_wire);
    }

    #[test]
    fn coalescing_replaces_one_watchers_edge_after_another_has_written_it() {
        use crate::{
            agent::ActivityState,
            terminal_ipc::{MAX_FRAME_BYTES, read_frame},
        };
        let queues = [DeliveryQueue::new(1, 8), DeliveryQueue::new(2, 8)];
        let chat_id = TerminalId::new();
        let proof = Arc::new(redraw(chat_id, 0).proof);
        let activity = |generation| ServerMessage::ChatActivity {
            chat_id,
            state: ActivityState::Working,
            generation,
            background: None,
        };
        publish(&proof, queues.iter(), || activity(1));
        assert_eq!(queues[0].queued(), 1);
        let mut codec = FrameCodec::new(MAX_FRAME_BYTES);
        let first = queues[0].pop().unwrap();
        first.write(&mut codec, &mut std::io::sink()).unwrap();

        let ordered = ServerMessage::HostShuttingDown;
        queues[1]
            .push(Outbound::broadcast(&proof, ordered.clone()))
            .unwrap();
        publish(&proof, queues.iter(), || activity(3));
        publish(&proof, queues.iter(), || activity(2));

        let mut bytes = Vec::new();
        for queue in &queues {
            queue.close_after_drain();
            while let Some(outbound) = queue.pop() {
                outbound.write(&mut codec, &mut bytes).unwrap();
            }
        }
        let mut bytes = bytes.as_slice();
        let messages: Vec<_> =
            std::iter::from_fn(|| read_frame::<ServerEnvelope>(&mut bytes).unwrap())
                .map(|envelope| envelope.message)
                .collect();
        assert_eq!(messages, [activity(3), activity(3), ordered]);
    }

    #[test]
    fn encoded_transcripts_keep_wire_bytes_and_bulk_page_credits() {
        use crate::terminal_ipc::{FrameCodec, PreparedResponse, ServerResponse, read_frame};
        let id = TerminalId::new();
        let proof = Arc::new(redraw(id, 0).proof);
        let snapshot = crate::chat::Snapshot {
            generation: 2,
            title: Some("answer λ".into()),
            ..Default::default()
        };
        let responses = [
            ServerResponse::ChatSnapshot {
                chat_id: id,
                snapshot: Some(snapshot.clone()),
            },
            ServerResponse::ChatUpdate {
                chat_id: id,
                update: crate::chat::presentation::Presentation {
                    base_generation: 1,
                    file_changes_unchanged: true,
                    metadata: snapshot,
                    order: vec![],
                    changes: vec![],
                    children: vec![],
                },
            },
            ServerResponse::ChatSnapshot {
                chat_id: id,
                snapshot: None,
            },
        ];
        for response in responses {
            let encoded = postcard::to_stdvec(&response).unwrap();
            let outgoing = Outbound::response(
                &proof,
                42,
                PreparedResponse::EncodedChat {
                    chat_id: id,
                    bytes: encoded,
                },
            );
            let mut bytes = Vec::new();
            outgoing
                .write(
                    &mut FrameCodec::new(crate::terminal_ipc::MAX_FRAME_BYTES),
                    &mut bytes,
                )
                .unwrap();
            let expected = ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(42),
                proof: (*proof).clone(),
                message: ServerMessage::Response { response },
            };
            let mut ordinary = Vec::new();
            crate::terminal_ipc::write_frame(&mut ordinary, &expected).unwrap();
            assert_eq!(bytes, ordinary);
            let mut refused = Vec::new();
            assert!(
                outgoing
                    .write(&mut FrameCodec::new(ordinary.len() - 5), &mut refused)
                    .is_err()
            );
            assert!(refused.is_empty(), "oversized relay wrote a partial frame");
            assert_eq!(
                read_frame::<ServerEnvelope>(&mut std::io::Cursor::new(bytes)).unwrap(),
                Some(expected)
            );
        }
        let queue = DeliveryQueue::new(1, 20);
        for request in 0..MAX_QUEUED_BULK_PAGES {
            queue
                .push(Outbound::response(
                    &proof,
                    request as u64,
                    PreparedResponse::EncodedChat {
                        chat_id: id,
                        bytes: vec![1],
                    },
                ))
                .unwrap();
        }
        assert_eq!(
            queue.push(Outbound::response(
                &proof,
                99,
                PreparedResponse::EncodedChat {
                    chat_id: id,
                    bytes: vec![1]
                }
            )),
            Err(DeliveryError::Full)
        );
    }

    fn redraw(terminal_id: TerminalId, generation: u64) -> ServerEnvelope {
        ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: None,
            proof: crate::model::HostSessionProof {
                host_session_id: HostSessionId::new("session"),
                boot_id: BootId::new("boot"),
                host_incarnation: HostIncarnation::new("incarnation"),
            },
            message: ServerMessage::Redraw {
                terminal_id,
                generation,
            },
        }
    }

    fn board(marker: u64) -> crate::work::Board {
        crate::work::Board {
            generated_at_unix_ms: marker,
            stale_after_days: 7,
            projects: Vec::new(),
            items: Vec::new(),
            linear_unavailable: Some("x".repeat(64 * 1024)),
        }
    }

    fn work_board(revision: u64) -> ServerEnvelope {
        let mut envelope = redraw(TerminalId::new(), 0);
        envelope.message = ServerMessage::WorkBoard {
            revision,
            board: Box::new(board(revision)),
        };
        envelope
    }

    #[test]
    fn an_older_client_receives_its_version_and_nothing_it_cannot_decode() {
        // Knows the first seven messages (through Error) and the first two
        // replies (Connected, Listed).
        let older = OlderClient::knowing(7, 7, 2);
        let queue = DeliveryQueue::new(1, 16);
        queue.speak_older(older);
        let reply = |request_id, response| {
            let mut envelope = redraw(TerminalId::new(), 0);
            envelope.request_id = Some(request_id);
            envelope.message = ServerMessage::Response { response };
            envelope
        };
        queue
            .push(reply(
                1,
                ServerResponse::Listed {
                    terminals: Vec::new(),
                },
            ))
            .unwrap();
        queue.push(reply(2, ServerResponse::Detached)).unwrap();
        let mut unknown = redraw(TerminalId::new(), 0);
        unknown.message = ServerMessage::ChatChanged {
            chat_id: TerminalId::new(),
        };
        queue.push(unknown).unwrap();
        queue.push(redraw(TerminalId::new(), 9)).unwrap();
        queue.close_after_drain();

        let delivered: Vec<_> = std::iter::from_fn(|| queue.pop()).collect();
        assert!(delivered.iter().all(|message| message.version == 7));
        assert_eq!(
            delivered.len(),
            3,
            "the undecodable notification is withheld"
        );
        assert!(matches!(
            delivered[0].message(),
            ServerMessage::Response {
                response: ServerResponse::Listed { .. }
            }
        ));
        assert_eq!(delivered[1].request_id, Some(2));
        assert!(matches!(
            delivered[1].message(),
            ServerMessage::Error(error) if error.code == ProtocolErrorCode::UnsupportedVersion
        ));
        assert!(matches!(
            delivered[2].message(),
            ServerMessage::Redraw { generation: 9, .. }
        ));
    }

    #[test]
    fn a_named_reply_reaches_an_older_client_as_it_was_asked_for() {
        use crate::terminal_ipc::{
            MAX_FRAME_BYTES,
            capabilities::Capability,
            named::{Frame, WorkspaceSequenceReply},
        };
        let queue = DeliveryQueue::new(1, 4);
        queue.speak_older(OlderClient::knowing(7, 7, 2));
        let proof = Arc::new(redraw(TerminalId::new(), 0).proof);
        let reply = NamedEnvelope::new(
            7,
            3,
            (*proof).clone(),
            Capability::WorkspaceSequenceNamed,
            WorkspaceSequenceReply {
                identity: uuid::Uuid::nil(),
                sequence: 9,
            },
        )
        .unwrap();
        queue.push(Outbound::named(&proof, reply)).unwrap();
        queue.close_after_drain();
        let mut bytes = Vec::new();
        queue
            .pop()
            .unwrap()
            .write(&mut FrameCodec::new(MAX_FRAME_BYTES), &mut bytes)
            .unwrap();
        let Some(Frame::Named(reply)) = FrameCodec::new(MAX_FRAME_BYTES)
            .read_decoding(&mut bytes.as_slice(), Frame::<ServerEnvelope>::decode)
            .unwrap()
        else {
            panic!("a request made by name is answered by name");
        };
        assert_eq!((reply.version, reply.request_id), (7, 3));
        let sequence: WorkspaceSequenceReply = reply.decode_payload().unwrap();
        assert_eq!(sequence.sequence, 9);
    }

    /// What the daemon writes to a CLI from before `ToolStatus::Waiting` is
    /// the same as for a running step, through the path that sends it.
    #[test]
    fn an_older_client_reads_a_waiting_step_as_running() {
        use crate::chat::*;
        let older = crate::host::client::older_clients::older_client(
            crate::terminal_ipc::CANDIDATE_LINE_PROTOCOL,
        )
        .unwrap();
        let chat_id = TerminalId::new();
        let delivered = |status, client: Option<OlderClient>| {
            let mut envelope = redraw(TerminalId::new(), 0);
            envelope.request_id = Some(3);
            envelope.message = ServerMessage::Response {
                response: ServerResponse::ChatFileChangePatches {
                    chat_id,
                    page: FileChangePage {
                        request_id: 8,
                        key: FileChangeKey {
                            source: FileChangeSource::Subagent {
                                id: "delegate".into(),
                            },
                            path: "a.rs".into(),
                        },
                        revision: 5,
                        patches: vec![FileChangePatch {
                            lines: crate::chat::LineOrigin::File,
                            ownership_unverified: false,
                            item_id: "edit".into(),
                            kind: ChangeKind::Updated,
                            status,
                            imported: false,
                            offset: 0,
                            total_bytes: 3,
                            diff: "+a\n".into(),
                            patch_too_large: false,
                        }],
                        next: None,
                        error: None,
                    },
                },
            };
            let mut outbound = Outbound::from(envelope);
            if let Some(client) = client {
                outbound = outbound.for_older(client).unwrap();
            }
            assert!(matches!(outbound.message(), ServerMessage::Response { .. }));
            let mut bytes = Vec::new();
            crate::terminal_ipc::write_frame(&mut bytes, &outbound.wire()).unwrap();
            bytes
        };
        assert_eq!(
            delivered(ToolStatus::Waiting, Some(older)),
            delivered(ToolStatus::Running, Some(older))
        );
        assert_ne!(
            delivered(ToolStatus::Waiting, None),
            delivered(ToolStatus::Running, None)
        );
    }

    #[test]
    fn work_board_bursts_keep_one_latest_payload_and_preserve_semantic_replies() {
        let queue = DeliveryQueue::new(1, 3);
        let accepted = |request_id| {
            let mut envelope = redraw(TerminalId::new(), 0);
            envelope.request_id = Some(request_id);
            envelope.message = ServerMessage::Response {
                response: ServerResponse::Accepted,
            };
            envelope
        };
        queue.push(accepted(1)).unwrap();
        queue.push(work_board(1)).unwrap();
        queue.push(accepted(2)).unwrap();
        // A queue at its count limit must still accept replacement snapshots.
        for revision in 2..=128 {
            queue.push(work_board(revision)).unwrap();
        }
        queue.push(work_board(4)).unwrap();
        {
            let state = queue.state.lock().unwrap();
            assert_eq!(state.ready.messages.len(), 3);
            assert_eq!(state.ready.slots.len(), 1);
            assert_eq!(state.ready.bulk_pages, 0);
        }
        assert_eq!(queue.pop().unwrap().request_id, Some(1));
        let published = queue.pop().unwrap();
        assert_eq!(published.request_id, None);
        assert!(matches!(published.into_message(),
            ServerMessage::WorkBoard { revision: 128, board }
                if board.generated_at_unix_ms == 128
                    && board.linear_unavailable.as_ref().unwrap().len() == 64 * 1024
        ));
        assert_eq!(queue.pop().unwrap().request_id, Some(2));
        // A drained slot cannot swallow the next publication.
        queue.push(work_board(129)).unwrap();
        assert!(matches!(
            queue.pop().unwrap().into_message(),
            ServerMessage::WorkBoard { revision: 129, .. }
        ));
    }

    #[test]
    fn work_board_publications_do_not_replace_another_daemon_proof() {
        let queue = DeliveryQueue::new(1, 2);
        queue.push(work_board(5)).unwrap();
        let mut replacement = work_board(1);
        replacement.proof.host_incarnation = HostIncarnation::new("replacement");
        queue.push(replacement.clone()).unwrap();
        assert!(matches!(
            queue.pop().unwrap().into_message(),
            ServerMessage::WorkBoard { revision: 5, .. }
        ));
        assert_eq!(queue.pop().unwrap().wire().proof, &replacement.proof);
    }

    #[test]
    fn work_board_replies_share_bulk_credit_without_coalescing_correlated_responses() {
        let reply = |request_id, response| {
            let mut envelope = work_board(99);
            envelope.request_id = Some(request_id);
            envelope.message = ServerMessage::Response { response };
            envelope
        };
        let pages = [
            ServerResponse::Work(crate::work::Response::Board(board(1))),
            ServerResponse::Work(crate::work::Response::Watching {
                revision: 2,
                board: Box::new(board(2)),
            }),
        ];
        for page in pages {
            let queue = DeliveryQueue::new(1, DEFAULT_CLIENT_QUEUE_CAPACITY);
            queue.push(reply(1, page.clone())).unwrap();
            queue.push(reply(2, page.clone())).unwrap();
            queue.push(work_board(3)).unwrap();
            queue.push(work_board(4)).unwrap();
            assert_eq!(queue.state.lock().unwrap().ready.bulk_pages, 2);
            let first = queue.pop().unwrap();
            assert_eq!(first.request_id, Some(1));
            assert!(matches!(first.into_message(),
                ServerMessage::Response { response } if response == page
            ));
            assert_eq!(queue.state.lock().unwrap().ready.bulk_pages, 1);
            queue
                .push(reply(3, ServerResponse::ChatListed { sessions: vec![] }))
                .unwrap();
            assert_eq!(queue.pop().unwrap().request_id, Some(2));
            assert_eq!(queue.state.lock().unwrap().ready.bulk_pages, 1);
            assert!(matches!(
                queue.pop().unwrap().into_message(),
                ServerMessage::WorkBoard { revision: 4, .. }
            ));
            queue.push(reply(4, page.clone())).unwrap();
            assert_eq!(queue.push(reply(5, page.clone())), Err(DeliveryError::Full));
            {
                let state = queue.state.lock().unwrap();
                assert_eq!(state.ready.bulk_pages, 0);
                assert!(state.ready.slots.is_empty());
            }
            let ServerMessage::Error(error) = queue.pop().unwrap().into_message() else {
                panic!("bulk overflow must explain why the connection closed")
            };
            assert_eq!(error.code, ProtocolErrorCode::QueueFull);
            assert!(error.retryable);
            assert_eq!(queue.push(reply(6, page)), Err(DeliveryError::Closed));
            assert!(queue.pop().is_none());
        }
    }

    #[test]
    fn stale_redraw_generation_cannot_replace_a_newer_one() {
        let queue = DeliveryQueue::new(1, 2);
        let terminal_id = TerminalId::new();
        queue.push(redraw(terminal_id, 8)).unwrap();
        queue.push(redraw(terminal_id, 3)).unwrap();
        queue.push(redraw(terminal_id, 11)).unwrap();

        let delivered = queue.pop().unwrap();
        assert!(matches!(
            delivered.into_message(),
            ServerMessage::Redraw { generation: 11, .. }
        ));
    }

    #[test]
    fn bell_storm_keeps_attention_and_completion_in_sequence() {
        let queue = DeliveryQueue::new(1, 2);
        let terminal_id = TerminalId::new();
        let mut envelope = redraw(terminal_id, 1);
        envelope.message = ServerMessage::Event {
            terminal_id,
            sequence: 1,
            event: crate::terminal_ipc::WireTerminalEvent::Bell,
        };
        queue.push(envelope.clone()).unwrap();
        envelope.message = ServerMessage::Event {
            terminal_id,
            sequence: 2,
            event: crate::terminal_ipc::WireTerminalEvent::Completed {
                exit_code: 0,
                signal: None,
                intentional: false,
            },
        };
        queue.push(envelope.clone()).unwrap();
        for sequence in 3..10_000 {
            envelope.message = ServerMessage::Event {
                terminal_id,
                sequence,
                event: crate::terminal_ipc::WireTerminalEvent::Bell,
            };
            queue.push(envelope.clone()).unwrap();
        }
        assert!(matches!(
            queue.pop().unwrap().into_message(),
            ServerMessage::Event {
                sequence: 1,
                event: crate::terminal_ipc::WireTerminalEvent::Bell,
                ..
            }
        ));
        assert!(matches!(
            queue.pop().unwrap().into_message(),
            ServerMessage::Event {
                sequence: 2,
                event: crate::terminal_ipc::WireTerminalEvent::Completed { .. },
                ..
            }
        ));
        // A new attention edge after the old slot drains must remain visible.
        queue.push(envelope).unwrap();
        assert!(matches!(
            queue.pop().unwrap().into_message(),
            ServerMessage::Event {
                sequence: 9999,
                event: crate::terminal_ipc::WireTerminalEvent::Bell,
                ..
            }
        ));
    }

    /// Coalescing is indexed by absolute position, so a redraw that was already
    /// delivered must not be mistaken for a queued slot to overwrite.
    #[test]
    fn a_redraw_queued_after_its_predecessor_drained_is_delivered() {
        let queue = DeliveryQueue::new(1, 8);
        let first = TerminalId::new();
        let second = TerminalId::new();
        queue.push(redraw(first, 1)).unwrap();
        queue.push(redraw(second, 1)).unwrap();
        assert!(matches!(
            queue.pop().unwrap().into_message(),
            ServerMessage::Redraw { generation: 1, .. }
        ));
        queue.push(redraw(first, 2)).unwrap();

        let mut generations = Vec::new();
        while let Some(message) = queue.pop() {
            let ServerMessage::Redraw {
                terminal_id,
                generation,
            } = message.into_message()
            else {
                panic!("queue delivered an unexpected message kind");
            };
            generations.push((terminal_id, generation));
            if generations.len() == 2 {
                break;
            }
        }
        assert_eq!(generations, vec![(second, 1), (first, 2)]);
    }

    #[test]
    fn native_activity_coalesces_without_consuming_unread_or_regressing_generation() {
        use crate::agent::ActivityState;
        let queue = DeliveryQueue::new(1, 2);
        let chat_id = TerminalId::new();
        let mut envelope = redraw(chat_id, 0);
        envelope.message = ServerMessage::ChatObserved { chat_id, epoch: 0 };
        queue.push(envelope.clone()).unwrap();
        for (generation, state) in [
            (3, ActivityState::Working),
            (5, ActivityState::Waiting),
            (4, ActivityState::Idle),
        ] {
            envelope.message = ServerMessage::ChatActivity {
                chat_id,
                state,
                generation,
                background: None,
            };
            queue.push(envelope.clone()).unwrap();
        }
        assert!(matches!(
            queue.pop().unwrap().into_message(),
            ServerMessage::ChatObserved { .. }
        ));
        assert!(matches!(
            queue.pop().unwrap().into_message(),
            ServerMessage::ChatActivity {
                state: ActivityState::Waiting,
                generation: 5,
                ..
            }
        ));
    }

    /// A client severed for backpressure must be able to report why, so the
    /// last frame it receives names the cause instead of being an EOF.
    #[test]
    fn text_copy_pages_share_bulk_backpressure_and_release_credit_when_drained() {
        let queue = DeliveryQueue::new(7, DEFAULT_CLIENT_QUEUE_CAPACITY);
        let chat_id = TerminalId::new();
        let source = crate::chat::TextCopySource {
            cache: uuid::Uuid::new_v4(),
            scope: crate::chat::TextCopyScope::Conversation,
            token: 1,
            revision: 1,
            bytes: (4 * crate::chat::TEXT_COPY_PAGE_BYTES) as u64,
        };
        let page = |request| {
            let mut envelope = redraw(chat_id, 0);
            envelope.request_id = Some(request);
            envelope.message = ServerMessage::Response {
                response: ServerResponse::ChatTextCopy {
                    chat_id,
                    page: crate::chat::TextCopyPage {
                        source: source.clone(),
                        offset: (request - 1) * crate::chat::TEXT_COPY_PAGE_BYTES as u64,
                        text: "x".repeat(crate::chat::TEXT_COPY_PAGE_BYTES),
                        done: request == 4,
                    },
                },
            };
            envelope
        };
        queue.push(page(1)).unwrap();
        queue.push(page(2)).unwrap();
        let first = queue.pop().unwrap();
        assert_eq!(first.request_id, Some(1));
        assert!(matches!(first.into_message(), ServerMessage::Response {
            response: ServerResponse::ChatTextCopy { page, .. }
        } if page.offset == 0 && page.text.len() == crate::chat::TEXT_COPY_PAGE_BYTES));
        // Draining one page admits the next; a third retained page must still
        // fail at the bulk limit, well before the ordinary 512-frame capacity.
        queue.push(page(3)).unwrap();
        assert_eq!(queue.push(page(4)), Err(DeliveryError::Full));
        assert_eq!(queue.push(page(4)), Err(DeliveryError::Closed));
        let delivered = queue.pop().unwrap();
        let ServerMessage::Error(error) = delivered.into_message() else {
            panic!("a stalled text-copy peer was not told why");
        };
        assert_eq!(error.code, ProtocolErrorCode::QueueFull);
        assert!(error.retryable);
        assert!(queue.pop().is_none());
    }

    #[test]
    fn held_broadcasts_follow_what_the_connection_queues_through_its_hold() {
        let id = TerminalId::new();
        let event = |sequence| {
            let mut envelope = redraw(id, 0);
            envelope.message = ServerMessage::Event {
                terminal_id: id,
                sequence,
                event: crate::terminal_ipc::WireTerminalEvent::ConversationTitleChanged {
                    title: format!("title {sequence}"),
                },
            };
            envelope
        };
        let mut reply = redraw(id, 0);
        reply.request_id = Some(1);
        reply.message = ServerMessage::Response {
            response: ServerResponse::Accepted,
        };
        let order = |queue: &DeliveryQueue| {
            queue.close_after_drain();
            std::iter::from_fn(|| queue.pop())
                .map(|queued| match queued.into_message() {
                    ServerMessage::Event { sequence, .. } => format!("event {sequence}"),
                    ServerMessage::Response { .. } => "reply".into(),
                    ServerMessage::HostShuttingDown => "shutdown".into(),
                    ServerMessage::Error(error) => format!("{:?}", error.code),
                    other => panic!("{other:?}"),
                })
                .collect::<Vec<_>>()
        };

        let queue = DeliveryQueue::new(7, 8);
        let hold = queue.replay_hold();
        queue.hold_terminal(id);
        // A live event from the terminal's worker thread.
        queue.push(event(2)).unwrap();
        queue.push(reply.clone()).unwrap();
        hold.push(event(1)).unwrap();
        drop(hold);
        queue.push(event(3)).unwrap();
        assert_eq!(order(&queue), ["reply", "event 1", "event 2", "event 3"]);

        // Held messages count toward the bound on what a client may owe.
        let queue = DeliveryQueue::new(7, 2);
        let hold = queue.replay_hold();
        queue.hold_terminal(id);
        queue.push(event(2)).unwrap();
        hold.push(event(1)).unwrap();
        assert_eq!(queue.push(event(3)), Err(DeliveryError::Full));
        assert_eq!(hold.push(event(4)), Err(DeliveryError::Closed));
        drop(hold);
        assert_eq!(order(&queue), ["QueueFull"]);

        // A shutdown notice makes the peer stop reading, so the writer
        // must drain earlier held frames before sending it.
        let queue = DeliveryQueue::new(7, 8);
        let hold = queue.replay_hold();
        queue.hold_terminal(id);
        queue.push(event(1)).unwrap();
        let mut shutdown = redraw(id, 0);
        shutdown.message = ServerMessage::HostShuttingDown;
        queue.push(shutdown).unwrap();
        queue.close_after_drain();
        assert_eq!(queue.push(event(2)), Err(DeliveryError::Closed));
        drop(hold);
        assert_eq!(order(&queue), ["event 1", "shutdown"]);
    }

    #[test]
    fn replay_holds_only_its_terminals_and_coalesces_after_the_replay_boundary() {
        use crate::terminal_ipc::WireTerminalEvent;

        let id = TerminalId::new();
        let other = TerminalId::new();
        let queue = DeliveryQueue::new(7, 7);
        let hold = queue.replay_hold();

        // Arming the hold must not update an earlier slot across the reply.
        queue.push(redraw(id, 1)).unwrap();
        queue.hold_terminal(id);
        queue.push(redraw(other, 2)).unwrap();
        queue.push(redraw(id, 2)).unwrap();
        let mut unrelated = redraw(id, 0);
        unrelated.message = ServerMessage::ChatChanged { chat_id: id };
        queue.push(unrelated).unwrap();
        let event = |sequence, event| {
            let mut envelope = redraw(id, 0);
            envelope.message = ServerMessage::Event {
                terminal_id: id,
                sequence,
                event,
            };
            envelope
        };
        queue.push(event(2, WireTerminalEvent::Bell)).unwrap();
        queue
            .push(event(
                3,
                WireTerminalEvent::TitleChanged {
                    title: "Live".into(),
                },
            ))
            .unwrap();
        let mut reply = redraw(id, 0);
        reply.request_id = Some(1);
        reply.message = ServerMessage::Response {
            response: ServerResponse::Accepted,
        };
        queue.push(reply).unwrap();
        assert_eq!(queue.queued(), 7);
        queue.push(redraw(id, 3)).unwrap();
        queue.push(redraw(id, 2)).unwrap();
        queue.push(event(4, WireTerminalEvent::Bell)).unwrap();
        assert_eq!(queue.queued(), 7);

        let next = || queue.pop().unwrap().into_message();
        assert_eq!(next(), redraw(id, 1).message);
        assert_eq!(next(), redraw(other, 2).message);
        assert_eq!(next(), ServerMessage::ChatChanged { chat_id: id });
        assert_eq!(queue.pop().unwrap().request_id, Some(1));
        hold.push(event(1, WireTerminalEvent::Bell)).unwrap();
        drop(hold);
        queue.close_after_drain();
        assert_eq!(next(), event(1, WireTerminalEvent::Bell).message);
        assert_eq!(next(), redraw(id, 3).message);
        assert_eq!(next(), event(2, WireTerminalEvent::Bell).message);
        assert!(matches!(next(), ServerMessage::Event { sequence: 3, .. }));
        assert!(queue.pop().is_none());
    }

    #[test]
    fn chat_attach_hold_defers_side_answers_behind_reply_and_deduplicates_extras() {
        let chat_id = TerminalId::new();
        let queue = DeliveryQueue::new(7, 8);
        let hold = queue.chat_attach_hold();

        let pre = crate::chat::SideAnswer::answered("pre-attach", "from before attach");
        let live = crate::chat::SideAnswer::answered("live-race", "arrived during attach");
        let side_envelope = |answer: &crate::chat::SideAnswer| {
            let mut envelope = redraw(chat_id, 0);
            envelope.message = ServerMessage::ChatSideAnswer {
                chat_id,
                answer: answer.clone(),
            };
            envelope
        };

        // Live side answers broadcast before ChatAttached must be held.
        queue.push(side_envelope(&pre)).unwrap();
        queue.push(side_envelope(&live)).unwrap();

        // The correlated attach reply goes ahead of the held side answers.
        let mut reply = redraw(chat_id, 0);
        reply.request_id = Some(42);
        reply.message = ServerMessage::Response {
            response: ServerResponse::Accepted,
        };
        queue.push(reply).unwrap();

        // Post-attach extras carry `pre` through `hold.push(...)`.
        hold.push(side_envelope(&pre)).unwrap();
        drop(hold);
        queue.close_after_drain();

        let first = queue.pop().unwrap();
        assert_eq!(first.request_id, Some(42));
        assert_eq!(
            queue.pop().unwrap().into_message(),
            ServerMessage::ChatSideAnswer {
                chat_id,
                answer: pre,
            }
        );
        assert_eq!(
            queue.pop().unwrap().into_message(),
            ServerMessage::ChatSideAnswer {
                chat_id,
                answer: live,
            }
        );
        assert!(queue.pop().is_none());
    }

    /// Pushes come from threads holding the host lock. An overflow discards
    /// a queue that can hold full terminal frames, so the writer frees them.
    #[test]
    fn overflow_leaves_freeing_the_discarded_messages_to_the_writer() {
        let proof = Arc::new(redraw(TerminalId::new(), 0).proof);
        let observed = || {
            Outbound::broadcast(
                &proof,
                ServerMessage::TerminalObserved {
                    terminal_id: TerminalId::new(),
                    epoch: 0,
                },
            )
        };
        for writer_aborts in [false, true] {
            let queue = DeliveryQueue::new(7, 2);
            queue.push(observed()).unwrap();
            queue.push(observed()).unwrap();
            assert_eq!(queue.push(observed()), Err(DeliveryError::Full));
            // Two discarded, the refused one, and the QueueFull notice.
            assert_eq!(
                Arc::strong_count(&proof),
                1 + 2 + 1 + 1,
                "the overflowing push freed what it discarded"
            );
            if writer_aborts {
                queue.abort("the writer failed");
                assert_eq!(Arc::strong_count(&proof), 1);
                assert!(queue.pop().is_none());
                continue;
            }
            let notice = queue.pop().unwrap();
            assert!(matches!(notice.message(), ServerMessage::Error(_)));
            assert_eq!(Arc::strong_count(&proof), 1 + 1);
            drop(notice);
            assert!(queue.pop().is_none());
            assert_eq!(Arc::strong_count(&proof), 1);
        }
    }

    #[test]
    fn overflow_reports_backpressure_on_the_wire_then_closes() {
        let queue = DeliveryQueue::new(7, 1);
        let mut envelope = redraw(TerminalId::new(), 1);
        envelope.request_id = Some(1);
        envelope.message = ServerMessage::Response {
            response: ServerResponse::Accepted,
        };
        queue.push(envelope.clone()).unwrap();
        assert_eq!(queue.push(envelope.clone()), Err(DeliveryError::Full));
        assert_eq!(queue.push(envelope), Err(DeliveryError::Closed));

        let delivered = queue.pop().unwrap();
        let ServerMessage::Error(error) = delivered.into_message() else {
            panic!("a severed client was not told why");
        };
        assert_eq!(error.code, ProtocolErrorCode::QueueFull);
        assert!(error.retryable);
        assert!(queue.pop().is_none());
    }

    #[test]
    fn candidates_changed_bursts_coalesce_into_one_queued_frame() {
        let proof = Arc::new(redraw(TerminalId::new(), 0).proof);
        let queue = DeliveryQueue::new(7, 2);
        for _ in 0..8 {
            queue
                .push(Outbound::broadcast(
                    &proof,
                    ServerMessage::CandidatesChanged,
                ))
                .unwrap();
        }
        queue.close_after_drain();
        assert_eq!(
            queue.pop().unwrap().into_message(),
            ServerMessage::CandidatesChanged
        );
        assert!(
            queue.pop().is_none(),
            "burst of CandidatesChanged notifications must coalesce into one queued frame"
        );
    }

    #[test]
    fn outbound_flush_notify_reports_ok_err_and_drop_disconnect() {
        let proof = Arc::new(redraw(TerminalId::new(), 0).proof);
        for expected in [true, false] {
            let (tx, rx) = crossbeam_channel::bounded(1);
            let outbound = Outbound::response(
                &proof,
                1,
                crate::terminal_ipc::PreparedResponse::Decoded(ServerResponse::Accepted),
            )
            .with_flush_notify(tx);
            outbound.notify_flushed(expected);
            assert_eq!(rx.recv(), Ok(expected));
        }
        let (tx, rx) = crossbeam_channel::bounded(1);
        let outbound = Outbound::response(
            &proof,
            2,
            crate::terminal_ipc::PreparedResponse::Decoded(ServerResponse::Accepted),
        )
        .with_flush_notify(tx);
        drop(outbound);
        assert!(
            rx.recv().is_err(),
            "dropping without flushing signals disconnect"
        );
    }
}
