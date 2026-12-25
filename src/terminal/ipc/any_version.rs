//! Seven things every version of cagents can ask every other's service.
//!
//! The rest of the wire is laid out for one [`PROTOCOL_VERSION`] and read by
//! those who know that number. An update, a linked computer that slept through
//! one and a window whose service was replaced all meet a number they don't
//! know, and must still learn who is there, see what is at work, and stop or
//! update it. A window also says there when a new version's window crashed.
//! These never depend on the number.
//!
//! They travel on the service's ordinary socket in ordinary frames. A payload
//! that begins with `{` is one of them: a JSON object asks, a JSON object
//! answers, as often as wanted on one connection, and nothing comes before it.
//! That byte would be protocol 123, older than any this build serves. A
//! service from before this contract closes the connection.
//!
//! What was released stays readable for good, so every field is optional,
//! unknown fields are ignored, words are plain text rather than enums, and a
//! field is only ever added. A field with nothing to say is left out, as `null`
//! makes an earlier release fail to read all of it. And since that release
//! does what it was asked without what it doesn't know, whatever limits or
//! delays a question needs a word of its own. `tests` holds what each release
//! wrote.

#[cfg(feature = "host")]
use std::io::Read;
use std::{
    io::{self, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    time::Instant,
};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::{
    FrameError, MAX_FRAME_BYTES, PROTOCOL_VERSION, ProtocolError,
    client_session::{DeadlineReader, DeadlineWriter, connect_until},
    framing::{read_frame_decoding, write_payload},
};
use crate::model::DaemonTurn;

/// The first byte of every payload of this contract, and of no other this
/// build can read.
const OPENING: u8 = b'{';

/// The longest question read.
#[cfg(feature = "host")]
const MAX_ASK_BYTES: usize = 64 * 1024;

pub const HELLO: &str = "hello";
pub const STATUS: &str = "status";
pub const WORK: &str = "work";
pub const STOP: &str = "stop";
pub const UPDATE: &str = "update";
pub const PREPARE: &str = "prepare";
pub const WINDOW_FAILED: &str = "window_failed";

/// Whether a payload read from the service's socket is one of these, and not
/// for the ordinary protocol.
pub fn is_any_version(payload: &[u8]) -> bool {
    payload.first() == Some(&OPENING)
}

/// One question. A service that doesn't know the word says so, with
/// [`Answer::unsupported`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Ask {
    pub ask: String,
    /// With [`UPDATE`]: the version folder to go on with. With
    /// [`WINDOW_FAILED`]: the one whose window crashed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<PathBuf>,
    /// With [`STOP`]: also when something is at work, which it ends.
    #[serde(skip_serializing_if = "is_false")]
    pub anyway: bool,
    /// With [`PREPARE`]: the version to get ready first, also before it is
    /// offered to everybody. Without it, the newest one offered.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// With [`WINDOW_FAILED`]: how it crashed, as one clause for a person, such
    /// as "its window crashed while opening".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
}

impl Ask {
    pub fn new(word: &str) -> Self {
        Self {
            ask: word.to_owned(),
            ..Self::default()
        }
    }
}

/// Exactly one field is set, named for the question it answers, or saying why
/// there is no answer.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Answer {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hello: Option<Hello>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<Status>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub work: Option<Work>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop: Option<Accepted>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub update: Option<Accepted>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prepare: Option<Accepted>,
    /// Accepted by that version while it is on trial, and the one before it
    /// comes back. Any other has nothing to do.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_failed: Option<Accepted>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refused: Option<Refused>,
    /// The word that was asked, which this service doesn't know.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unsupported: Option<String>,
}

/// Who is there.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Hello {
    /// The release, as a person reads it.
    pub version: String,
    /// The number its ordinary messages are laid out for.
    pub protocol: u16,
    /// The lowest number of a client that it still serves.
    pub oldest_protocol: u16,
    /// The folder of the version that runs, which holds `bin`. Absent for a
    /// service that runs from anywhere else.
    #[serde(skip_serializing_if = "has_no_text")]
    pub tree: Option<PathBuf>,
    pub pid: u32,
    /// Which of the services it is that took over from each other in this
    /// boot. Absent for one that doesn't count them, and the next after that
    /// begins anew, so only together with `pid` does it name one service.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn: Option<DaemonTurn>,
    /// Whether it answers ordinary requests: not yet while it takes over from
    /// another, and no longer once it stops.
    pub serving: bool,
    /// What it can be asked here.
    pub asks: Vec<String>,
}

/// What it says of updates is told by a service whose [`Hello::asks`] has
/// [`UPDATE`], and of getting them ready by one that has [`PREPARE`]. From any
/// other, a missing field means that it doesn't know.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Status {
    pub serving: bool,
    pub stopping: bool,
    /// What it took over and hasn't connected to again.
    pub returning: u64,
    /// Why it doesn't go on by itself, in one sentence.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trouble: Option<String>,
    /// The version folder that is about to take this one's place.
    #[serde(skip_serializing_if = "has_no_text")]
    pub updating: Option<PathBuf>,
    /// The last one that was to and didn't, until another is asked for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub update_failed: Option<UpdateFailed>,
    pub chats: u64,
    /// Every terminal that runs, also one that shows a chat counted above.
    pub terminals: u64,
    /// How many agents in those are at work, how many wait for the person, and
    /// how many finished and left something running.
    pub working: u64,
    pub waiting: u64,
    pub left_running: u64,
    /// The version this computer can go to at once.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next: Option<Next>,
    /// How far it is with getting one ready, or why that did not work; absent
    /// when there is nothing to do.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preparing: Option<Preparing>,
}

/// A version that lies here complete, verified and tried out.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Next {
    pub version: String,
    /// The folder [`Ask::to`] names to go on with it.
    #[serde(skip_serializing_if = "has_no_text")]
    pub tree: Option<PathBuf>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Preparing {
    /// `looking` for a version, `fetching`, `verifying`, `trying` it out,
    /// `offline` when it goes on once there is a network, or `failed`. A
    /// reader takes a word it doesn't know for one that goes on, unless there
    /// is a `why`.
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Of `size` bytes that have to be fetched.
    #[serde(skip_serializing_if = "is_zero")]
    pub received: u64,
    #[serde(skip_serializing_if = "is_zero")]
    pub size: u64,
    /// Why it stopped, in one sentence. Present only when it did.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
}

impl Preparing {
    pub const LOOKING: &str = "looking";
    pub const FETCHING: &str = "fetching";
    pub const VERIFYING: &str = "verifying";
    pub const TRYING: &str = "trying";
    pub const OFFLINE: &str = "offline";
    pub const FAILED: &str = "failed";
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdateFailed {
    /// The version folder it was to go on with.
    #[serde(skip_serializing_if = "has_no_text")]
    pub to: Option<PathBuf>,
    /// One clause for a person, such as "it wasn't ready in time".
    pub why: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Work {
    pub sessions: Vec<Session>,
    /// How many more there are than fit in one answer.
    #[serde(skip_serializing_if = "is_zero")]
    pub more: u64,
}

/// One chat or terminal that the service hosts. A terminal that shows a chat
/// listed here has no entry of its own.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Session {
    pub id: String,
    /// `chat` or `terminal`.
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// `working`, `waiting` for the person, `left_running` for one that
    /// finished while something it started goes on, or `idle`; absent for what
    /// is no agent, as a plain shell. A reader takes a word it doesn't know
    /// for `working`, which is the careful guess.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// The provider's name, for an agent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(skip_serializing_if = "has_no_text")]
    pub directory: Option<PathBuf>,
}

impl Session {
    pub const WORKING: &str = "working";
    pub const WAITING: &str = "waiting";
    pub const LEFT_RUNNING: &str = "left_running";
    pub const IDLE: &str = "idle";
}

/// It was understood and begins. How it goes on is read with [`HELLO`] and
/// [`STATUS`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Accepted {
    pub accepted: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Refused {
    /// One sentence for a person.
    pub why: String,
    /// Whether asking again later can succeed with nothing else changed.
    pub retry: bool,
    /// One of the words below, where a program can do better than show `why`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl Refused {
    /// Something is at work that this would end. With [`Ask::anyway`] it does.
    pub const WORK: &str = "work";
    /// Whoever asks may not, however often.
    pub const CALLER: &str = "caller";
    /// Another version is taking over just now.
    pub const UPDATE: &str = "update";
    /// This cagents was built from source or belongs to a system package, so
    /// it doesn't get new versions itself.
    pub const INSTALLER: &str = "installer";
    /// The question can't be read.
    pub const UNREADABLE: &str = "unreadable";

    pub fn because(reason: &str, why: impl Into<String>) -> Self {
        Self {
            why: why.into(),
            retry: false,
            reason: Some(reason.to_owned()),
        }
    }
}

impl From<ProtocolError> for Refused {
    fn from(error: ProtocolError) -> Self {
        Self {
            why: error.message,
            retry: error.retryable,
            reason: None,
        }
    }
}

#[derive(Debug, Error)]
pub enum AskError {
    /// Nobody listens there.
    #[error("the background service could not be reached: {0}")]
    Unreachable(#[source] io::Error),
    /// Somebody listens who closed the connection on the question. A service
    /// from before this contract always does, and one that ends may.
    #[error("the background service gave no answer; it may be from an older cagents")]
    Closed,
    /// It said something in its ordinary protocol instead: that it serves as
    /// many clients as it can, or that it is ending. Asking again tells.
    #[error("the background service can't answer just now")]
    Busy,
    /// It answered that it won't say.
    #[error("the background service refused: {0}")]
    Refused(String),
    #[error("the background service did not answer: {0}")]
    Interrupted(#[source] io::Error),
    #[error("the background service's answer could not be read: {0}")]
    Unreadable(#[source] serde_json::Error),
}

impl From<FrameError> for AskError {
    fn from(error: FrameError) -> Self {
        Self::Interrupted(match error {
            FrameError::Io(error) => error,
            error => io::Error::new(io::ErrorKind::InvalidData, error),
        })
    }
}

/// Asks the service behind `socket`, of whatever version, one thing.
pub fn ask(socket: &Path, ask: &Ask, deadline: Instant) -> Result<Answer, AskError> {
    let mut stream = connect_until(socket, deadline, || false).map_err(AskError::Unreachable)?;
    ask_on(&mut stream, ask, deadline)
}

/// [`ask`] on a connection that has carried nothing else.
pub fn ask_on(stream: &mut UnixStream, ask: &Ask, deadline: Instant) -> Result<Answer, AskError> {
    match write_any_version(&mut DeadlineWriter::new(stream, deadline), ask) {
        // It may have refused the connection and closed it; why is still there
        // to read.
        Err(FrameError::Io(error)) if closed(&error) => {}
        written => written?,
    }
    let payload = match read_frame_decoding(
        &mut DeadlineReader::new(stream, deadline),
        MAX_FRAME_BYTES,
        |payload| Ok(payload.to_vec()),
    ) {
        Ok(Some(payload)) => payload,
        Ok(None) => return Err(AskError::Closed),
        Err(FrameError::Io(error)) if closed(&error) => return Err(AskError::Closed),
        Err(error) => return Err(error.into()),
    };
    if !is_any_version(&payload) {
        return Err(AskError::Busy);
    }
    serde_json::from_slice(&payload).map_err(AskError::Unreadable)
}

/// Who serves behind `socket`.
pub fn hello(socket: &Path, deadline: Instant) -> Result<Hello, AskError> {
    let answer = ask(socket, &Ask::new(HELLO), deadline)?;
    // Every service that knows this contract knows this question.
    answer.hello.ok_or_else(|| {
        AskError::Refused(
            answer
                .refused
                .map_or_else(|| "it did not say why".to_owned(), |refused| refused.why),
        )
    })
}

fn closed(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::UnexpectedEof
    )
}

/// A question, or what to answer where there is none to read.
#[cfg(feature = "host")]
pub type Asked = Result<Ask, Refused>;

/// What a connection to the service begins with.
#[cfg(feature = "host")]
pub enum First<T> {
    Ask(Asked),
    /// A frame of the ordinary protocol.
    Ordinary(T),
}

/// Reads a connection's first frame, which `ordinary` decodes unless it is one
/// of these questions.
#[cfg(feature = "host")]
pub fn read_first<T>(
    reader: &mut impl Read,
    maximum: usize,
    ordinary: impl FnOnce(&[u8]) -> Result<T, FrameError>,
) -> Result<Option<First<T>>, FrameError> {
    read_frame_decoding(reader, maximum, |payload| {
        if is_any_version(payload) {
            Ok(First::Ask(decode_ask(payload)))
        } else {
            ordinary(payload).map(First::Ordinary)
        }
    })
}

/// The next question on a connection that began with one of these. Nothing
/// more can be read from it after one that is refused.
#[cfg(feature = "host")]
pub fn read_ask(reader: &mut impl Read) -> Result<Option<Asked>, FrameError> {
    match read_frame_decoding(reader, MAX_ASK_BYTES, |payload| Ok(decode_ask(payload))) {
        Err(FrameError::InvalidLength { actual, .. }) if actual > MAX_ASK_BYTES => {
            Ok(Some(Err(too_long())))
        }
        read => read,
    }
}

/// What can't be read is answered too: a connection that closes on a question
/// is how a service from before this contract is told.
#[cfg(feature = "host")]
fn decode_ask(payload: &[u8]) -> Asked {
    if payload.len() > MAX_ASK_BYTES {
        return Err(too_long());
    }
    serde_json::from_slice(payload).map_err(|error| {
        Refused::because(
            Refused::UNREADABLE,
            format!("The question can't be read: {error}"),
        )
    })
}

#[cfg(feature = "host")]
fn too_long() -> Refused {
    Refused::because(Refused::UNREADABLE, "The question is too long")
}

/// Writes one question or answer.
pub fn write_any_version<T: Serialize>(
    writer: &mut impl Write,
    value: &T,
) -> Result<(), FrameError> {
    let payload = serde_json::to_vec(value).map_err(io::Error::from)?;
    write_payload(writer, &payload)
}

/// A path that isn't Unicode can't be said in JSON. Left out, it costs the
/// answer one field and not the rest.
fn has_no_text(path: &Option<PathBuf>) -> bool {
    path.as_deref().and_then(Path::to_str).is_none()
}

fn is_false(value: &bool) -> bool {
    !value
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

// No protocol a build reads may begin as this contract does.
const _: () = assert!(super::CANDIDATE_LINE_PROTOCOL > OPENING as u16);
const _: () = assert!(PROTOCOL_VERSION > OPENING as u16);

#[cfg(test)]
mod tests;
