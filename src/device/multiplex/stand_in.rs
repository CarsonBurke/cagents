//! Answers greetings in the daemon's place.
//!
//! Every daemon connection begins with a greeting, and its first request waits
//! for the daemon's answer. Over a link that is a round trip on each of the
//! dozens of connections a window makes as it opens, and on nearly every read
//! and action after that. But a daemon says the same of itself to everyone who
//! comes through one session, for as long as it runs. So the window's end of
//! the session remembers what it said, and tells the next who asks.
//!
//! The daemon is greeted all the same, and its own answer is held back and
//! compared. Nothing it says reaches a connection before that, and one whose
//! daemon says something else than was said here ends, as when a daemon goes
//! away right after its answer.
//!
//! That is rare, since a daemon is only answered for while another connection
//! to it through the same session is open, and it so still runs. While the
//! link or the daemon keeps someone waiting, greetings are left to the daemon
//! as well: a connection that has yet to be answered can still move to another
//! session, and a daemon that hangs mustn't seem to reply.
use crate::{
    model::HostSessionProof,
    terminal::ipc::{
        ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ServerEnvelope, ServerMessage,
        ServerResponse,
        capabilities::{Capabilities, Capability, Hello, Trailer},
        client_session::validate_handshake,
        write_frame,
    },
};
use std::time::{Duration, Instant};

/// How long the daemon may answer nobody after a greeting was answered here
/// before it is no longer answered for: as long as a request waits for its
/// reply. A link that is busy with a large transfer takes seconds too, and
/// that is when a round trip costs most.
const PATIENCE: Duration = Duration::from_secs(5);
/// How often the daemon may turn out to say something else than was said here
/// before the session leaves its greetings to it. One that was just replaced
/// does so once. What would make it do so time and again isn't known here.
const MISTAKES: u8 = 3;
/// A frame longer than this answers no plain greeting.
const LONGEST: usize = 64 * 1024;
/// The length before each frame of the daemon's protocol.
const PREFIX: usize = size_of::<u32>();

/// A plain greeting: from a client of this version, that resumes nothing.
#[derive(Clone, Debug)]
pub(super) struct Asked {
    request_id: u64,
    expected_host: Option<HostSessionProof>,
    offer: Trailer,
    /// Its length as the client wrote it.
    length: usize,
}

impl Asked {
    /// The greeting that `said` begins with.
    pub(super) fn read(said: &[u8]) -> Option<Self> {
        let hello = Hello::<ClientEnvelope>::decode(first_frame(said)?).ok()?;
        let offer = Trailer {
            capabilities: hello.capabilities.ok()??,
            device_id: hello.device_id,
            turn: hello.turn,
        };
        // Whoever says anything that isn't understood here may be answered
        // something that isn't either.
        let mut understood = Vec::new();
        write_frame(&mut understood, &offer.with_frame(&hello.envelope)).ok()?;
        if !said.starts_with(&understood) {
            return None;
        }
        let ClientEnvelope {
            version: PROTOCOL_VERSION,
            request_id,
            proof: None,
            request:
                ClientRequest::Connect {
                    expected_host,
                    resume,
                },
        } = hello.envelope
        else {
            return None;
        };
        resume.is_empty().then_some(Self {
            request_id,
            expected_host,
            offer,
            length: understood.len(),
        })
    }

    /// What `payload`, the first that a daemon said to this, tells of it.
    fn answer(&self, payload: &[u8]) -> Option<Answer> {
        let hello = Hello::decode_answer(payload).ok()?;
        validate_handshake(&hello.envelope, PROTOCOL_VERSION, self.request_id).ok()?;
        let ServerMessage::Response {
            response: ServerResponse::Connected { proof, resumed },
        } = hello.envelope.message
        else {
            return None;
        };
        let trailer = Trailer {
            capabilities: hello.capabilities.ok()??,
            device_id: hello.device_id,
            turn: hello.turn,
        };
        resumed.is_empty().then_some(Answer { proof, trailer })
    }
}

/// The payload of the frame that `said` begins with, once all of it is there.
fn first_frame(said: &[u8]) -> Option<&[u8]> {
    let (&length, rest) = said.split_first_chunk()?;
    rest.get(..u32::from_be_bytes(length) as usize)
}

/// What a daemon says of itself to who greets it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Answer {
    proof: HostSessionProof,
    trailer: Trailer,
}

impl Answer {
    /// This as the daemon would write it to who asked.
    fn frame(&self, asked: &Asked) -> Option<Vec<u8>> {
        let mut frame = Vec::new();
        let envelope = ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(asked.request_id),
            proof: self.proof.clone(),
            message: ServerMessage::Response {
                response: ServerResponse::Connected {
                    proof: self.proof.clone(),
                    resumed: Vec::new(),
                },
            },
        };
        write_frame(&mut frame, &self.trailer.with_frame(envelope)).ok()?;
        Some(frame)
    }
}

/// A greeting that the daemon has yet to answer.
#[derive(Debug)]
pub(super) struct Greeted {
    asked: Asked,
    /// What it was answered here.
    told: Option<Answer>,
    /// What has arrived of the daemon's answer.
    heard: Vec<u8>,
}

impl Greeted {
    /// One that waits for the daemon's answer.
    pub(super) fn new(asked: Asked) -> Self {
        Self {
            asked,
            told: None,
            heard: Vec::new(),
        }
    }

    /// The length of the greeting.
    pub(super) fn length(&self) -> usize {
        self.asked.length
    }
}

/// What a daemon's first words came to.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Reply {
    /// They aren't all there yet.
    Part,
    /// The answer of the daemon with that number. The connection already had
    /// it from here if some of it, `held` bytes, was held back.
    Answer { daemon: u32, held: usize },
    /// Something that says nothing to the next who greets it.
    Other,
    /// Something else than the connection was told here.
    Contradiction,
}

/// The daemon that answers now.
struct Known {
    /// Tells it from those before it.
    number: u32,
    /// What it said to all who asked so far, taken together.
    answer: Answer,
    /// All that they said they understand.
    offered: Capabilities,
    /// Whether nothing has spoken against it since it last answered.
    certain: bool,
}

impl Known {
    /// What it will say to who asked, unless it would refuse them or hasn't
    /// been offered all that before.
    fn will_say(&self, asked: &Asked) -> Option<Answer> {
        let (said, offer) = (self.answer.trailer, asked.offer);
        let capabilities = said.capabilities.intersect(offer.capabilities);
        let answer = Answer {
            proof: self.answer.proof.clone(),
            trailer: Trailer {
                capabilities,
                device_id: said
                    .device_id
                    .filter(|_| capabilities.contains(Capability::DeviceIdentity)),
                turn: said.turn,
            },
        };
        let another = asked
            .expected_host
            .as_ref()
            .is_some_and(|host| *host != answer.proof)
            || offer
                .device_id
                .is_some_and(|device| Some(device) != answer.trailer.device_id);
        let offered = offer.capabilities.intersect(self.offered) == offer.capabilities;
        (offered && !another).then_some(answer)
    }

    /// Whether it could have said `answer` to who offered `offer`.
    fn may_have_said(&self, answer: &Answer, offer: Capabilities) -> bool {
        let offered = offer.intersect(self.offered);
        let (before, now) = (self.answer.trailer, answer.trailer);
        self.answer.proof == answer.proof
            && before.turn == now.turn
            && before.capabilities.intersect(offered) == now.capabilities.intersect(offered)
            && (before.device_id == now.device_id || !offered.contains(Capability::DeviceIdentity))
    }
}

/// What a session knows of the daemon that answers at its other end.
#[derive(Default)]
pub(super) struct StandIn {
    known: Option<Known>,
    /// How many there were.
    daemons: u32,
    /// Since when the daemon has answered nobody, though a greeting was
    /// answered here.
    owed: Option<Instant>,
    mistakes: u8,
}

impl StandIn {
    /// What the daemon will answer `asked`, and what is then expected of it,
    /// if that can be told. `runs` says whether another connection is open to
    /// the daemon with that number.
    pub(super) fn answer(
        &mut self,
        asked: &Asked,
        now: Instant,
        runs: impl FnOnce(u32) -> bool,
    ) -> Option<(Vec<u8>, Greeted)> {
        if self
            .owed
            .is_some_and(|since| now.saturating_duration_since(since) >= PATIENCE)
        {
            self.doubt();
        }
        let known = self
            .known
            .as_ref()
            .filter(|known| known.certain && self.mistakes < MISTAKES && runs(known.number))?;
        let answer = known.will_say(asked)?;
        let frame = answer.frame(asked)?;
        let greeted = Greeted {
            told: Some(answer),
            ..Greeted::new(asked.clone())
        };
        Some((frame, greeted))
    }

    /// Notes that a connection was given such an answer.
    pub(super) fn answered(&mut self, now: Instant) {
        self.owed.get_or_insert(now);
    }

    /// Takes in what the daemon says first on a connection, and leaves in
    /// `said` what the connection is to be given of it.
    pub(super) fn hear(&mut self, greeted: &mut Greeted, said: &mut Vec<u8>) -> Reply {
        let Greeted { asked, told, heard } = greeted;
        heard.extend_from_slice(said);
        if told.is_some() {
            said.clear();
        }
        let Some(&length) = heard.first_chunk() else {
            return Reply::Part;
        };
        let length = PREFIX + u32::from_be_bytes(length) as usize;
        if length <= LONGEST && heard.len() < length {
            return Reply::Part;
        }
        let answer = first_frame(heard).and_then(|payload| asked.answer(payload));
        match (answer, told) {
            (Some(answer), None) => Reply::Answer {
                daemon: self.learn(answer, asked.offer.capabilities),
                held: 0,
            },
            (Some(answer), Some(told)) if answer == *told => {
                *said = heard.split_off(length);
                Reply::Answer {
                    daemon: self.learn(answer, asked.offer.capabilities),
                    held: length,
                }
            }
            (_, None) => {
                self.doubt();
                Reply::Other
            }
            (_, Some(_)) => {
                // Whoever else was told the same is wrong for the same reason.
                if self.known.as_ref().is_some_and(|known| known.certain) {
                    self.mistakes = self.mistakes.saturating_add(1);
                }
                self.doubt();
                Reply::Contradiction
            }
        }
    }

    /// Notes what the daemon answered to who offered `offer`, and returns its
    /// number.
    fn learn(&mut self, answer: Answer, offer: Capabilities) -> u32 {
        self.owed = None;
        if let Some(known) = &mut self.known
            && known.may_have_said(&answer, offer)
        {
            let (before, now) = (&mut known.answer.trailer, answer.trailer);
            before.capabilities = before.capabilities.union(now.capabilities);
            before.device_id = before.device_id.or(now.device_id);
            known.offered = known.offered.union(offer);
            known.certain = true;
            return known.number;
        }
        self.daemons += 1;
        self.known = Some(Known {
            number: self.daemons,
            answer,
            offered: offer,
            certain: true,
        });
        self.daemons
    }

    /// Leaves greetings to the daemon until it has answered one again.
    pub(super) fn doubt(&mut self) {
        if let Some(known) = &mut self.known {
            known.certain = false;
        }
        self.owed = None;
    }
}

#[cfg(test)]
mod tests;
