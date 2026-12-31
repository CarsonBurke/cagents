//! Every daemon connection a process makes to a device over one carrier session.
//!
//! Without this, each connection ran its own `ssh … cagents daemon bridge`:
//! a process and about eight descriptors here, and an sshd session and a
//! bridge process on the device, per card and chat. A window with ninety of
//! them ran out of descriptors, and a cold start of many could exceed sshd's
//! `MaxStartups`. Here, one session per transport carries numbered streams in
//! frames of our own, with per-stream credit so a reader that stops cannot
//! stall the rest. The device side opens each stream's daemon connection as
//! the per-connection bridge did, starting the daemon unless `--no-start`, and
//! answers with the same receipts, so the window classifies a failure as
//! before. A device whose cagents predates this keeps the per-connection
//! bridge (#5654).
//!
//! What the device says is packed for a window that can unpack it
//! ([`packed`]). Whoever connects speaks first, and that travels with the
//! request to open the stream rather than a round trip later; see
//! [`Waiting::told`]. As a rule it is a greeting that this computer's side can
//! answer in the daemon's place, so that the first request follows at once
//! ([`stand_in`]).
//!
//! The device side passes bytes and reads none of them, so it serves whatever
//! version of cagents runs at either end. An update of the device ends the
//! streams whose daemon ended, and leaves the session: the next stream reaches
//! the daemon that took over. Once another cagents is installed, the bridge
//! hands the session with its open streams on to it ([`carry`]). Only where it
//! couldn't yet, and no daemon listens, does the session end, so that the
//! installed version starts one.
use super::shared_ssh::{Admission, DIAL_POLL, Plan};
use super::*;
use crate::descriptor::transient_accept_error;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::File,
    io::{Read, Write},
    sync::mpsc,
};

mod carry;
mod packed;
mod stand_in;
pub(super) use carry::serve_stdio;
use stand_in::{Asked, Greeted, Reply, StandIn};

/// The one version both sides speak; a device answering another is told
/// nothing it cannot read, and the window keeps the per-connection bridge.
const VERSION: u16 = 1;
const HELLO: &[u8] = b"cagents-multiplex";
/// The largest frame payload: data is cut to it, so one stream's transfer
/// interleaves with the others' replies.
const MAX_PAYLOAD: usize = 64 * 1024;
const HEADER: usize = 9;
/// Bytes a side may send on one stream before the other has passed them on.
const WINDOW: usize = 256 * 1024;
/// Framed bytes queued for the session beyond which no stream is read until
/// the carrier takes them.
const OUTBOUND_LIMIT: usize = 1024 * 1024;
/// How long a connection may take over its first words before the device is
/// asked to open it without them. As a rule they are there at once.
const FIRST_WORDS: Duration = Duration::from_millis(if cfg!(test) { 500 } else { 10 });
/// How long the device may leave what it answers at once without a word of any
/// kind before the daemon is no longer answered for. A round trip is well under
/// a second on any link worth using, and one that is busy delivers something.
const DOUBT: Duration = Duration::from_secs(1);
/// How often a session with streams is asked to answer, and how long it may
/// take before no new stream is given to it.
const PING_INTERVAL: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 10 });
const PING_DEADLINE: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 10 });
/// How long a silent session keeps its connections once the device answers
/// on another: the link may only have paused, and be about to deliver what
/// it held up.
const REPLACED_GRACE: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 5 });
/// How long after one attempt to reach the device around a silent session
/// the next may follow, until SSH itself gives the silent one up.
const REPLACE_RETRY: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 5 });
/// How long the device goes without a byte from a window that has streams
/// before it takes the window for gone.
///
/// Longer than any silence a window comes back from. The last ping before a
/// link stalls can be [`PING_INTERVAL`] old. SSH at the window rides out a
/// stall of up to [`SSH_GIVES_UP`], and TCP, which doubles its wait after each
/// try, can take as long again to send what the stall held up. The rest is
/// for timers that run late.
const WINDOW_GONE: Duration = PING_INTERVAL
    .saturating_add(SSH_GIVES_UP.saturating_mul(2))
    .saturating_add(Duration::from_secs(20));

/// How long this computer has to have slept for its links to be asked at
/// once whether they still carry anything, and how often a loop with
/// connections looks. A shorter sleep than this a link outlives.
const SLEPT: Duration = if cfg!(test) {
    Duration::from_millis(100)
} else {
    Duration::from_secs(5)
};
/// How long a session has to answer that before new connections use
/// another. Shorter than [`PING_DEADLINE`], since a sleep is what most often
/// takes a link without a word and someone is likely waiting. A round trip
/// is well under a second on any link worth using, and one that is late only
/// has a second session tried: what the first carries stays on it.
const WAKE_DEADLINE: Duration = if cfg!(test) {
    Duration::from_millis(200)
} else {
    Duration::from_secs(3)
};
/// How long after the first attempt after a wake the second may follow, as
/// when the network takes a few seconds to return. Those after it wait
/// [`REPLACE_RETRY`] again. Just past the shortest time a failed dial holds
/// others back.
const WAKE_RETRY: Duration = if cfg!(test) {
    Duration::from_millis(300)
} else {
    Duration::from_millis(2500)
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum Kind {
    Hello = 1,
    Open = 2,
    Opened = 3,
    Refused = 4,
    Data = 5,
    Credit = 6,
    Eof = 7,
    Close = 8,
    Ping = 9,
    Pong = 10,
    GoAway = 11,
    /// Part of what the device packed; see [`packed`].
    Packed = 12,
}

impl Kind {
    fn from_u8(value: u8) -> Option<Self> {
        Some(match value {
            1 => Self::Hello,
            2 => Self::Open,
            3 => Self::Opened,
            4 => Self::Refused,
            5 => Self::Data,
            6 => Self::Credit,
            7 => Self::Eof,
            8 => Self::Close,
            9 => Self::Ping,
            10 => Self::Pong,
            11 => Self::GoAway,
            12 => Self::Packed,
            _ => return None,
        })
    }
}

/// Why the device could not open a stream, as the per-connection bridge's
/// receipts said it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Refusal {
    /// Its daemon is not running, and `--no-start` said not to start it.
    Absent,
    /// The daemon's lease is held but it is not accepting connections.
    Transitioning {
        reservation_only: bool,
    },
    /// The device's cagents was replaced since this session started, and a new
    /// session runs the new one. 0.2.19 and older say it whenever that is so,
    /// newer ones only where no daemon listens and they would have to start
    /// one.
    Stale,
    Failed(String),
}

impl Refusal {
    fn encode(&self) -> Vec<u8> {
        match self {
            Self::Absent => vec![1],
            Self::Transitioning {
                reservation_only: false,
            } => vec![2],
            Self::Transitioning {
                reservation_only: true,
            } => vec![3],
            Self::Stale => vec![4],
            Self::Failed(text) => {
                let mut payload = vec![5];
                let text = text.as_bytes();
                payload.extend_from_slice(&text[..text.len().min(MAX_PAYLOAD - 1)]);
                payload
            }
        }
    }

    fn decode(payload: &[u8]) -> Self {
        match payload.first() {
            Some(1) => Self::Absent,
            Some(2) => Self::Transitioning {
                reservation_only: false,
            },
            Some(3) => Self::Transitioning {
                reservation_only: true,
            },
            Some(4) => Self::Stale,
            Some(5) => Self::Failed(String::from_utf8_lossy(&payload[1..]).into_owned()),
            // A later version's. Only this stream is lost to it.
            _ => Self::Failed("it gave a reason this cagents does not know".into()),
        }
    }

    /// What the window records for a stream the device refused, as it did
    /// from the per-connection bridge's exit and receipts.
    fn failure(&self, peer: &str) -> StreamFailure {
        match self {
            Self::Absent => StreamFailure {
                daemon_missing: true,
                diagnostic: Some(DaemonNotRunning.to_string()),
                ..StreamFailure::default()
            },
            Self::Transitioning { reservation_only } => StreamFailure {
                held_lease_daemon_present: Some(!reservation_only),
                diagnostic: Some(
                    DaemonTransitioning {
                        reservation_only: *reservation_only,
                    }
                    .to_string(),
                ),
                ..StreamFailure::default()
            },
            Self::Stale => StreamFailure {
                diagnostic: Some(format!("cagents on {peer} was replaced")),
                ..StreamFailure::default()
            },
            Self::Failed(text) => StreamFailure {
                diagnostic: Some(format!("{peer} could not open a daemon connection: {text}")),
                ..StreamFailure::default()
            },
        }
    }
}

fn protocol(what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("device multiplexing: {what}"),
    )
}

struct Frame {
    kind: Kind,
    stream: u32,
    payload: Vec<u8>,
}

/// Frames as they arrive, in whatever pieces the pipe gives them.
#[derive(Default)]
struct Decoder {
    buffer: Vec<u8>,
    start: usize,
}

impl Decoder {
    fn extend(&mut self, bytes: &[u8]) {
        if self.start > 0 && self.start == self.buffer.len() {
            self.buffer.clear();
            self.start = 0;
        }
        self.buffer.extend_from_slice(bytes);
    }

    /// The next whole frame. One of a kind this version doesn't know is
    /// passed over, so that a later version can say more.
    fn next(&mut self) -> io::Result<Option<Frame>> {
        loop {
            let available = &self.buffer[self.start..];
            if available.len() < HEADER {
                self.compact();
                return Ok(None);
            }
            let kind = Kind::from_u8(available[0]);
            let stream = u32::from_be_bytes(available[1..5].try_into().unwrap());
            let length = u32::from_be_bytes(available[5..9].try_into().unwrap()) as usize;
            if length > MAX_PAYLOAD {
                return Err(protocol("a frame larger than allowed"));
            }
            if available.len() < HEADER + length {
                self.compact();
                return Ok(None);
            }
            let payload = available[HEADER..HEADER + length].to_vec();
            self.start += HEADER + length;
            if let Some(kind) = kind {
                return Ok(Some(Frame {
                    kind,
                    stream,
                    payload,
                }));
            }
        }
    }

    /// What arrived of a frame that isn't whole yet.
    fn rest(&self) -> &[u8] {
        &self.buffer[self.start..]
    }

    fn compact(&mut self) {
        if self.start > 0 {
            self.buffer.drain(..self.start);
            self.start = 0;
        }
    }
}

/// Adds one frame to `bytes`.
fn put(bytes: &mut VecDeque<u8>, kind: Kind, stream: u32, payload: &[u8]) {
    debug_assert!(payload.len() <= MAX_PAYLOAD);
    bytes.push_back(kind as u8);
    bytes.extend(stream.to_be_bytes());
    bytes.extend((payload.len() as u32).to_be_bytes());
    bytes.extend(payload);
}

/// Framed bytes waiting for the session's pipe.
#[derive(Default)]
struct Outbound {
    /// What the pipe is given next.
    bytes: VecDeque<u8>,
    /// Takes what is said, once the other side asked for it packed.
    packer: Option<packed::Packer>,
}

impl Outbound {
    fn push(&mut self, kind: Kind, stream: u32, payload: &[u8]) {
        match &mut self.packer {
            Some(packer) => packer.push(kind, stream, payload),
            None => put(&mut self.bytes, kind, stream, payload),
        }
    }

    fn len(&self) -> usize {
        self.bytes.len() + self.packer.as_ref().map_or(0, packed::Packer::waiting)
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn full(&self) -> bool {
        self.len() >= OUTBOUND_LIMIT
    }

    /// Writes what the pipe takes now. More is packed only once it took the
    /// rest: the longer a slow link lets it wait, the more is packed together.
    fn flush(&mut self, writer: &mut File) -> io::Result<()> {
        loop {
            while !self.bytes.is_empty() {
                let (front, _) = self.bytes.as_slices();
                match writer.write(front) {
                    Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                    Ok(written) => drop(self.bytes.drain(..written)),
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                    Err(error) => return Err(error),
                }
            }
            match &mut self.packer {
                Some(packer) if packer.waiting() > 0 => packer.pack(&mut self.bytes)?,
                _ => return Ok(()),
            }
        }
    }

    /// Packs what is said from now on, for a window that looks that far back.
    fn pack(&mut self, look_back: u8) -> io::Result<()> {
        if self.packer.is_none() {
            self.packer = Some(packed::Packer::new(look_back)?);
        }
        Ok(())
    }

    /// Packs what was said until now and no more, so that all there is to
    /// send is in `bytes`.
    fn stop_packing(&mut self) -> io::Result<()> {
        match self.packer.take() {
            Some(packer) => packer.finish(&mut self.bytes),
            None => Ok(()),
        }
    }
}

/// One stream's socket and the bytes between it and the session.
struct Relay {
    socket: UnixStream,
    /// From the other side, not yet written to the socket.
    inbound: VecDeque<u8>,
    /// Bytes this side may still send the other.
    credit: usize,
    /// Written to the socket since credit was last returned.
    consumed: usize,
    /// The socket's read side ended, and the other side was told.
    read_done: bool,
    /// The other side ended: the socket's write side closes once `inbound`
    /// is written.
    peer_done: bool,
    /// Nothing more is written to the socket: the other side ended, or the
    /// socket's own end was closed.
    write_done: bool,
}

enum Pumped {
    Open,
    /// The stream is over, cleanly or not; the other side was told.
    Ended,
}

impl Relay {
    fn new(socket: UnixStream) -> io::Result<Self> {
        socket.set_nonblocking(true)?;
        Ok(Self {
            socket,
            inbound: VecDeque::new(),
            credit: WINDOW,
            consumed: 0,
            read_done: false,
            peer_done: false,
            write_done: false,
        })
    }

    /// The relay of a socket whose first bytes the other side already has: it
    /// took `taken` of them as it opened the stream.
    fn opened(socket: UnixStream, taken: usize) -> io::Result<Self> {
        let mut relay = Self::new(socket)?;
        (&relay.socket).read_exact(&mut vec![0; taken])?;
        relay.credit -= taken;
        Ok(relay)
    }

    fn events(&self, outbound: &Outbound) -> libc::c_short {
        let mut events = 0;
        if !self.read_done && self.credit > 0 && !outbound.full() {
            events |= libc::POLLIN;
        }
        if !self.inbound.is_empty() {
            events |= libc::POLLOUT;
        }
        events
    }

    /// What to poll for this stream. `poll` reports a hang-up whatever is
    /// asked, so a socket wanting nothing is left out until it does, except
    /// once its read side has ended, when a hang-up is how the far end
    /// closing it entirely is seen. After that the other side's frames are
    /// all there is to wait for.
    fn pollfd(&self, outbound: &Outbound) -> libc::pollfd {
        let events = self.events(outbound);
        let watched = events != 0 || self.read_done && !self.write_done;
        pollfd(if watched { self.socket.as_raw_fd() } else { -1 }, events)
    }

    fn receive(&mut self, payload: &[u8]) -> io::Result<()> {
        if self.inbound.len() + payload.len() > WINDOW {
            return Err(protocol("a stream sent beyond its credit"));
        }
        self.inbound.extend(payload);
        Ok(())
    }

    /// Whether the other side still counts this stream among its own. Once
    /// both ends are done it may not, though some of what it sent is yet to be
    /// written here.
    fn shared(&self) -> bool {
        !(self.read_done && self.peer_done)
    }

    /// Whether neither end has ended it.
    fn flows(&self) -> bool {
        !self.read_done && !self.peer_done
    }

    /// Moves what is ready between the socket and the session.
    fn pump(&mut self, stream: u32, revents: libc::c_short, outbound: &mut Outbound) -> Pumped {
        match self.pump_io(stream, revents, outbound) {
            Ok(true) => Pumped::Ended,
            Ok(false) => Pumped::Open,
            Err(_) => {
                outbound.push(Kind::Close, stream, &[1]);
                Pumped::Ended
            }
        }
    }

    fn pump_io(
        &mut self,
        stream: u32,
        revents: libc::c_short,
        outbound: &mut Outbound,
    ) -> io::Result<bool> {
        if revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0
            && !self.read_done
            && self.credit > 0
        {
            let mut buffer = [0u8; MAX_PAYLOAD];
            let limit = self.credit.min(MAX_PAYLOAD);
            match (&self.socket).read(&mut buffer[..limit]) {
                Ok(0) => {
                    self.read_done = true;
                    outbound.push(Kind::Eof, stream, &[]);
                }
                Ok(count) => {
                    self.credit -= count;
                    outbound.push(Kind::Data, stream, &buffer[..count]);
                }
                // Closed with something unread. What it wrote came first.
                Err(error) if error.kind() == io::ErrorKind::ConnectionReset => {
                    self.read_done = true;
                    outbound.push(Kind::Eof, stream, &[]);
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(error) => return Err(error),
            }
        }
        if self.read_done && revents & (libc::POLLHUP | libc::POLLERR) != 0 {
            // Closed entirely at this end: nothing more can be written to it.
            self.write_done = true;
        }
        self.write_ready(stream, outbound)?;
        Ok(self.over(stream, outbound))
    }

    /// Whether the stream is over. The other side hears of it if it could
    /// still take it for open, but only once it has written all it was sent:
    /// from then on it reads nothing more there, and a service that can't get
    /// rid of what it says may never read the rest.
    fn over(&self, stream: u32, outbound: &mut Outbound) -> bool {
        let written = self.credit == WINDOW;
        let over = self.read_done && self.write_done && (self.peer_done || written);
        if over && !self.peer_done {
            outbound.push(Kind::Close, stream, &[0]);
        }
        over
    }

    fn write_ready(&mut self, stream: u32, outbound: &mut Outbound) -> io::Result<()> {
        while !self.inbound.is_empty() && !self.write_done {
            let (front, _) = self.inbound.as_slices();
            match (&self.socket).write(front) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(written) => {
                    self.inbound.drain(..written);
                    self.consumed += written;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                // Its end was closed. What was written there before is still
                // read, and only then is the stream over: a service that is
                // replaced says so last.
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::BrokenPipe
                            | io::ErrorKind::ConnectionReset
                            | io::ErrorKind::NotConnected
                    ) =>
                {
                    self.write_done = true;
                }
                Err(error) => return Err(error),
            }
        }
        if self.write_done {
            // Nobody takes this any more. It counts as taken, or the other
            // side could wait for room before it takes the rest.
            self.consumed += self.inbound.len();
            self.inbound.clear();
        }
        if self.consumed >= WINDOW / 4 || (self.inbound.is_empty() && self.consumed > 0) {
            outbound.push(Kind::Credit, stream, &(self.consumed as u32).to_be_bytes());
            self.consumed = 0;
        }
        if self.peer_done && self.inbound.is_empty() && !self.write_done {
            self.write_done = true;
            let _ = self.socket.shutdown(std::net::Shutdown::Write);
        }
        Ok(())
    }

    /// Applies a frame the other side sent for this stream. Returns whether
    /// the stream is over.
    fn apply(&mut self, frame: &Frame, stream: u32, outbound: &mut Outbound) -> io::Result<bool> {
        match frame.kind {
            Kind::Data => {
                self.receive(&frame.payload)?;
                // Written at once where the socket takes it, so a quiet
                // poll never holds a reply.
                if self.write_ready(stream, outbound).is_err() {
                    outbound.push(Kind::Close, stream, &[1]);
                    return Ok(true);
                }
            }
            Kind::Credit => {
                let grant = u32::from_be_bytes(
                    frame
                        .payload
                        .as_slice()
                        .try_into()
                        .map_err(|_| protocol("a malformed credit"))?,
                );
                self.credit = (self.credit + grant as usize).min(WINDOW);
            }
            Kind::Eof => {
                self.peer_done = true;
                if self.write_ready(stream, outbound).is_err() {
                    outbound.push(Kind::Close, stream, &[1]);
                    return Ok(true);
                }
            }
            Kind::Close if frame.payload.first() == Some(&1) => {
                reset(&self.socket);
                return Ok(true);
            }
            Kind::Close => {
                // The other side's socket closed entirely: what it sent is
                // still written here, and nothing more is read to send it.
                self.read_done = true;
                self.peer_done = true;
                if self.write_ready(stream, outbound).is_err() {
                    return Ok(true);
                }
            }
            _ => return Err(protocol("an unexpected stream frame")),
        }
        Ok(self.over(stream, outbound))
    }
}

/// Ends `socket` with a reset, as the connection the other side lost did.
fn reset(socket: &UnixStream) {
    // Unix sockets have no reset; a closed one reads as EOF. Shutting both
    // directions is the nearest, and the reader sees the end at once.
    let _ = socket.shutdown(std::net::Shutdown::Both);
}

/// Ends a connection that reached no daemon. Why is recorded before its owner
/// sees the end, so that they can tell an absent daemon from a lost connection.
fn fail(socket: &UnixStream, status: &StreamStatus, failure: StreamFailure) {
    *status.failure.lock().unwrap_or_else(|p| p.into_inner()) = failure;
    status
        .awaiting
        .store(false, std::sync::atomic::Ordering::Release);
    reset(socket);
}

/// Reads what `socket` has now and leaves it there.
fn peek<'a>(socket: &UnixStream, buffer: &'a mut [u8]) -> io::Result<&'a [u8]> {
    // SAFETY: the buffer is valid for the call, and as long as it says.
    let count = unsafe {
        libc::recv(
            socket.as_raw_fd(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            libc::MSG_PEEK | libc::MSG_DONTWAIT,
        )
    };
    usize::try_from(count)
        .map(|count| &buffer[..count])
        .map_err(|_| io::Error::last_os_error())
}

fn pollfd(fd: libc::c_int, events: libc::c_short) -> libc::pollfd {
    libc::pollfd {
        fd,
        events,
        revents: 0,
    }
}

fn poll(descriptors: &mut [libc::pollfd], timeout: Option<Duration>) -> io::Result<()> {
    let timeout = timeout.map_or(-1, |timeout| {
        libc::c_int::try_from(timeout.as_millis().max(1)).unwrap_or(libc::c_int::MAX)
    });
    // SAFETY: every descriptor is owned by the caller for this call.
    if unsafe {
        libc::poll(
            descriptors.as_mut_ptr(),
            descriptors.len() as libc::nfds_t,
            timeout,
        )
    } < 0
    {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    Ok(())
}

/// What one [`fill`] found in the pipe.
struct Filled {
    /// Whether it had any bytes, be they part of a frame or whole ones.
    received: bool,
    ended: bool,
}

/// Reads what the pipe has into `decoder`.
fn fill(reader: &mut File, decoder: &mut Decoder) -> io::Result<Filled> {
    let mut buffer = [0u8; 64 * 1024];
    let mut received = false;
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => {
                return Ok(Filled {
                    received,
                    ended: true,
                });
            }
            Ok(count) => {
                received = true;
                decoder.extend(&buffer[..count]);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                return Ok(Filled {
                    received,
                    ended: false,
                });
            }
            Err(error) => return Err(error),
        }
    }
}

fn hello() -> Vec<u8> {
    let mut payload = HELLO.to_vec();
    payload.extend(VERSION.to_be_bytes());
    payload
}

fn check_hello(frame: &Frame) -> io::Result<()> {
    if frame.kind != Kind::Hello
        || frame.payload.len() < HELLO.len() + 2
        || &frame.payload[..HELLO.len()] != HELLO
    {
        return Err(protocol("the other side did not say hello"));
    }
    // What a later version may add after its number is passed over.
    let number = HELLO.len()..HELLO.len() + 2;
    let version = u16::from_be_bytes(frame.payload[number].try_into().unwrap());
    if version != VERSION {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("device multiplexing: version {version}, not {VERSION}"),
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// The device side: `cagents daemon bridge --multiplex`.

/// When the device last heard from the window, by which it tells one that is
/// gone from one with nothing to say. A computer that goes to sleep or loses
/// its network ends nothing, and sshd may keep its session for hours, during
/// which the daemon would take the person to be there still.
struct Heard {
    last: Instant,
    /// Whether the window pings. One that never has may rightly be silent.
    pings: bool,
}

impl Heard {
    /// Takes in what one read of the session found. Any bytes count, even
    /// part of a frame: a long upload over a slow link can hold a ping up.
    fn note(&mut self, received: bool, now: Instant) {
        if received {
            self.last = now;
        }
    }

    /// When the window is to be taken for gone if nothing more comes from it.
    /// It pings only while it has `streams`, so without them its silence says
    /// nothing.
    fn gone_at(&self, streams: bool) -> Option<Instant> {
        (self.pings && streams).then(|| self.last + WINDOW_GONE)
    }
}

/// The device's end of a session: everything one `cagents` has to know to go
/// on where another stopped.
struct Bridged {
    input: File,
    output: File,
    decoder: Decoder,
    outbound: Outbound,
    relays: HashMap<u32, Relay>,
    greeted: bool,
    /// Whether the window pings; see [`Heard`].
    pings: bool,
}

impl Bridged {
    fn new(input: File, output: File) -> Self {
        let mut outbound = Outbound::default();
        outbound.push(Kind::Hello, 0, &hello());
        Self {
            input,
            output,
            decoder: Decoder::default(),
            outbound,
            relays: HashMap::new(),
            greeted: false,
            pings: false,
        }
    }
}

/// What the window said on a stream before the daemon's connection was there
/// to take it.
///
/// 0.2.25 and older drop it. [`Kind::Opened`] says how much of what came with
/// the request to open the stream was taken, and that it does tells the window
/// that the rest is taken too.
#[derive(Default)]
struct Opening {
    /// How much of it came with the request.
    asked_with: usize,
    said: Vec<u8>,
    ended: bool,
}

impl Opening {
    fn new(said: Vec<u8>) -> Self {
        Self {
            asked_with: said.len(),
            said,
            ended: false,
        }
    }

    fn receive(&mut self, payload: &[u8]) -> io::Result<()> {
        if self.said.len() + payload.len() > WINDOW {
            return Err(protocol("a stream sent beyond its credit"));
        }
        self.said.extend_from_slice(payload);
        Ok(())
    }
}

type Open = Arc<dyn Fn() -> Result<UnixStream, Refusal> + Send + Sync>;

/// Serves one session until this computer's side ends it, or is gone without
/// having done so. `open` connects one stream to the daemon, and may wait for
/// it to start. Returns the session with its open streams as soon as
/// `replaced`, asked now and then, says that another cagents is to go on with
/// it.
fn serve(
    session: Bridged,
    open: Open,
    replaced: impl FnMut() -> bool,
) -> io::Result<Option<Bridged>> {
    serve_by(session, open, replaced, Instant::now)
}

/// [`serve`], by the time `clock` tells.
fn serve_by(
    session: Bridged,
    open: Open,
    mut replaced: impl FnMut() -> bool,
    clock: impl Fn() -> Instant,
) -> io::Result<Option<Bridged>> {
    let Bridged {
        mut input,
        mut output,
        mut decoder,
        mut outbound,
        mut relays,
        mut greeted,
        pings,
    } = session;
    nonblocking(&input)?;
    nonblocking(&output)?;
    let (wake_reader, wake_writer) = UnixStream::pair()?;
    wake_reader.set_nonblocking(true)?;
    let (opened_sender, opened) = mpsc::channel::<(u32, Result<UnixStream, Refusal>)>();
    // Streams being opened, and those the window gave up on meanwhile.
    let mut opening: HashMap<u32, Opening> = HashMap::new();
    let mut abandoned: HashSet<u32> = HashSet::new();
    let mut hand_on = false;
    let mut input_done = false;
    let mut heard = Heard {
        last: clock(),
        pings,
    };
    loop {
        outbound.flush(&mut output)?;
        if input_done && outbound.is_empty() {
            return Ok(None);
        }
        // Whoever goes on can't wait for what a thread of this one opens, and
        // isn't given more to send than a session usually holds.
        if hand_on && greeted && !input_done && opening.is_empty() && !outbound.full() {
            // It may be a version that doesn't pack. One that does is asked
            // to by the next ping.
            outbound.stop_packing()?;
            return Ok(Some(Bridged {
                input,
                output,
                decoder,
                outbound,
                relays,
                greeted,
                pings: heard.pings,
            }));
        }
        let ids = relays.keys().copied().collect::<Vec<_>>();
        let mut descriptors = vec![
            pollfd(
                if input_done { -1 } else { input.as_raw_fd() },
                libc::POLLIN,
            ),
            pollfd(
                output.as_raw_fd(),
                if outbound.is_empty() {
                    0
                } else {
                    libc::POLLOUT
                },
            ),
            pollfd(wake_reader.as_raw_fd(), libc::POLLIN),
        ];
        descriptors.extend(ids.iter().map(|id| relays[id].pollfd(&outbound)));
        let gone_at = heard.gone_at(relays.values().any(Relay::shared));
        poll(
            &mut descriptors,
            gone_at.map(|at| at.saturating_duration_since(clock())),
        )?;
        if descriptors[1].revents & (libc::POLLERR | libc::POLLHUP) != 0 && outbound.is_empty() {
            // This computer stopped reading: the session is over.
            return Ok(None);
        }
        if descriptors[0].revents != 0 {
            let filled = fill(&mut input, &mut decoder)?;
            input_done = filled.ended;
            heard.note(filled.received, clock());
            while let Some(frame) = decoder.next()? {
                if !greeted {
                    match check_hello(&frame) {
                        // The window read this side's hello too, and keeps a
                        // stream per connection; nothing more is said.
                        Err(error) if error.kind() == io::ErrorKind::Unsupported => {
                            return Ok(None);
                        }
                        result => result?,
                    }
                    greeted = true;
                    continue;
                }
                match frame.kind {
                    Kind::Open => {
                        let stream = frame.stream;
                        if relays.contains_key(&stream)
                            || opening
                                .insert(stream, Opening::new(frame.payload))
                                .is_some()
                        {
                            return Err(protocol("a stream opened twice"));
                        }
                        abandoned.remove(&stream);
                        let (open, sender, wake) = (
                            open.clone(),
                            opened_sender.clone(),
                            wake_writer.try_clone()?,
                        );
                        // Each open on its own, since one may wait for the
                        // daemon to start.
                        let spawned = thread::Builder::new()
                            .name("cagents-bridge-open".into())
                            .spawn(move || {
                                let _ = sender.send((stream, open()));
                                let _ = (&wake).write(&[1]);
                            });
                        if let Err(error) = spawned {
                            opening.remove(&stream);
                            outbound.push(
                                Kind::Refused,
                                stream,
                                &Refusal::Failed(error.to_string()).encode(),
                            );
                        }
                    }
                    Kind::Ping => {
                        heard.pings = true;
                        if let Some(look_back) = packed::asked(&frame.payload) {
                            outbound.pack(look_back)?;
                        }
                        outbound.push(Kind::Pong, 0, &frame.payload);
                        // Often enough for a session with streams, which is
                        // the only one worth handing on. Said once, it holds
                        // until what is being opened is open.
                        hand_on = hand_on || replaced();
                    }
                    Kind::Data | Kind::Credit | Kind::Eof | Kind::Close => {
                        if let Some(relay) = relays.get_mut(&frame.stream) {
                            if relay.apply(&frame, frame.stream, &mut outbound)? {
                                relays.remove(&frame.stream);
                            }
                        } else if let Some(opening) = opening.get_mut(&frame.stream) {
                            match frame.kind {
                                Kind::Data => opening.receive(&frame.payload)?,
                                Kind::Eof => opening.ended = true,
                                Kind::Close => {
                                    abandoned.insert(frame.stream);
                                }
                                _ => {}
                            }
                        }
                    }
                    _ => return Err(protocol("an unexpected frame from the window")),
                }
            }
            if input_done {
                // The window ended the session; its streams end with it.
                relays.clear();
                continue;
            }
        }
        // Only after reading, so that what arrived while this was held up
        // counts. The streams end as when the window ends the session, but
        // what is left to send waits for nobody.
        if heard
            .gone_at(relays.values().any(Relay::shared))
            .is_some_and(|at| clock() >= at)
        {
            return Ok(None);
        }
        if descriptors[2].revents != 0 {
            let mut drained = [0u8; 64];
            while matches!((&wake_reader).read(&mut drained), Ok(count) if count > 0) {}
            while let Ok((stream, result)) = opened.try_recv() {
                let early = opening.remove(&stream).unwrap_or_default();
                if abandoned.remove(&stream) {
                    continue;
                }
                match result.and_then(|socket| {
                    Relay::new(socket).map_err(|error| Refusal::Failed(error.to_string()))
                }) {
                    Ok(mut relay) => {
                        // An older window doesn't read this.
                        let taken = (early.asked_with as u32).to_be_bytes();
                        outbound.push(Kind::Opened, stream, &taken);
                        relay.receive(&early.said)?;
                        relay.peer_done = early.ended;
                        if relay.write_ready(stream, &mut outbound).is_ok() {
                            relays.insert(stream, relay);
                        } else {
                            outbound.push(Kind::Close, stream, &[1]);
                        }
                    }
                    Err(refusal) => {
                        outbound.push(Kind::Refused, stream, &refusal.encode());
                        if refusal == Refusal::Stale {
                            outbound.push(Kind::GoAway, 0, &[]);
                        }
                    }
                }
            }
        }
        for (index, id) in ids.iter().enumerate() {
            let revents = descriptors[3 + index].revents;
            if revents == 0 {
                continue;
            }
            if let Some(relay) = relays.get_mut(id)
                && let Pumped::Ended = relay.pump(*id, revents, &mut outbound)
            {
                relays.remove(id);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// This computer's side.

/// A connection the window accepted, waiting for the device to open it.
struct Waiting {
    socket: UnixStream,
    status: Arc<StreamStatus>,
    /// Already sent again once, after a session that had gone stale.
    retried: bool,
    /// Since when it has waited for a session, until it is given to one.
    since: Option<std::time::SystemTime>,
    /// Until when its first words are waited for.
    speaks_by: Instant,
    /// How many bytes of them went along with the request to open it.
    ///
    /// The socket keeps them until the device says that it took them. Older
    /// versions don't, and are then sent them like all the rest. They are also
    /// there for the next session, should this one not get as far. A service
    /// may so hear them twice, the first time from a session that went silent,
    /// which whatever a connection begins with has to bear.
    told: usize,
    /// The greeting they are, if it is a plain one.
    asked: Option<Asked>,
}

impl Waiting {
    fn new(socket: UnixStream, status: Arc<StreamStatus>) -> Self {
        Self {
            socket,
            status,
            retried: false,
            since: Some(std::time::SystemTime::now()),
            speaks_by: Instant::now() + FIRST_WORDS,
            told: 0,
            asked: None,
        }
    }

    /// Whether it has said something, or ended.
    fn has_spoken(&self) -> bool {
        !peek(&self.socket, &mut [0]).is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock)
    }
}

/// Since when the carrier has said to wait for another session's dial, and
/// whether that wait began for an unattended attempt.
#[derive(Clone, Copy)]
struct AdmissionWait {
    since: std::time::SystemTime,
    unattended: bool,
}

struct Connected {
    relay: Relay,
    status: Arc<StreamStatus>,
    /// Its greeting, until the daemon has answered it.
    greeted: Option<Greeted>,
    /// The daemon that did, as [`stand_in`] tells them apart.
    daemon: Option<u32>,
    /// How much was said with the request to open it, until the device has.
    /// Only the greeting that was answered here: its owner goes on at once.
    opening: Option<usize>,
}

impl Connected {
    /// Takes in what the daemon says, and out of it what the owner was already
    /// told here. Returns whether that was right.
    fn hear(&mut self, said: &mut Vec<u8>, stand_in: &mut StandIn) -> bool {
        let Some(greeted) = &mut self.greeted else {
            return true;
        };
        match stand_in.hear(greeted, said) {
            Reply::Part => return true,
            Reply::Answer { daemon, held } => {
                self.daemon = Some(daemon);
                // The device has as much credit to get back.
                self.relay.consumed += held;
            }
            Reply::Other => {}
            Reply::Contradiction => return false,
        }
        self.greeted = None;
        true
    }
}

/// A question whether the device still answers.
#[derive(Clone, Copy)]
struct Ping {
    token: u64,
    sent: Instant,
    /// How long the device has to say anything at all.
    within: Duration,
}

struct Session {
    link: Link,
    decoder: packed::Unpacker,
    outbound: Outbound,
    /// The carrier diagnostics and the session’s progress.
    status: Arc<StreamStatus>,
    greeting: Greeting,
    waiting: HashMap<u32, Waiting>,
    connected: HashMap<u32, Connected>,
    /// The device asked for no new streams, or stopped answering pings.
    retiring: bool,
    started: Instant,
    /// Streams this session was asked to open and that went to another
    /// when it stopped answering, or ended here before it had; what it says
    /// of them later is moot.
    moved: HashSet<u32>,
    ping: Option<Ping>,
    next_ping: Instant,
    /// When the device last sent anything.
    heard: Instant,
    /// From when on it is doubtful whether the device still answers, unless it
    /// sends anything before that.
    doubtful_from: Option<Instant>,
    stand_in: StandIn,
    /// Since when the device has answered on a newer session while this one
    /// stayed silent.
    outlived: Option<Instant>,
    output_done: bool,
}

/// Why a session's waiting connections go elsewhere when it ends.
enum Ended {
    /// The device's cagents has no multiplexing: they go to per-connection
    /// streams.
    Unsupported,
    Failed,
}

/// Outcome of a session's [`Session::keepalive`] check.
struct Keepalive {
    waiting: Vec<Waiting>,
    /// When this session started, if it was abandoned because it failed to
    /// reach the device within its link's `reach_within` limit.
    unreached_started: Option<Instant>,
}

/// Remaining connect timeout after an unreached shared-master attempt
/// elapsed `elapsed`, clamped to whole seconds in `1..=CONNECT_TIMEOUT` so
/// the fallback dial never extends total connect time past
/// [`CONNECT_TIMEOUT`].
fn remaining_connect_timeout(elapsed: Duration) -> Duration {
    let remaining = CONNECT_TIMEOUT.saturating_sub(elapsed);
    Duration::from_secs(remaining.as_secs().max(1))
}

impl Session {
    fn start(transport: &Transport, plan: Plan) -> Result<Self, StartFailure> {
        Self::with_link(
            transport
                .carrier
                .connect(&transport.device, transport.no_start, plan)?,
        )
    }

    fn with_link(mut link: Link) -> Result<Self, StartFailure> {
        let status = Arc::new(StreamStatus::new(None, link.peer_reached, link.diagnostics));
        nonblocking(&link.input)
            .and_then(|()| nonblocking(&link.output))
            .and_then(|()| link.lifecycle.start_diagnostics(&status))
            .map_err(|error| StartFailure {
                carrier: link.diagnostics,
                error,
            })?;
        let mut outbound = Outbound::default();
        outbound.push(Kind::Hello, 0, &hello());
        // Only to have the device pack from the start: nobody waits for the
        // answer.
        outbound.push(Kind::Ping, 0, &packed::ping(0));
        let _ = outbound.flush(&mut link.input);
        Ok(Self {
            link,
            decoder: packed::Unpacker::default(),
            outbound,
            status,
            greeting: Greeting::Pending,
            waiting: HashMap::new(),
            connected: HashMap::new(),
            retiring: false,
            started: Instant::now(),
            moved: HashSet::new(),
            ping: None,
            next_ping: Instant::now() + PING_INTERVAL,
            heard: Instant::now(),
            doubtful_from: None,
            stand_in: StandIn::default(),
            outlived: None,
            output_done: false,
        })
    }

    fn open(&mut self, id: u32, mut waiting: Waiting, now: Instant) {
        // The stream got as far as its session has.
        *waiting
            .status
            .session
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(self.status.clone());
        let mut buffer = [0; MAX_PAYLOAD];
        let mut first = peek(&waiting.socket, &mut buffer).unwrap_or_default();
        waiting.asked = Asked::read(first);
        if let Some((answer, greeted)) = self.answer(&waiting, now) {
            first = &first[..greeted.length()];
            let relay = Relay::opened(waiting.socket, first.len())
                .and_then(|relay| (&relay.socket).write_all(&answer).map(|()| relay));
            let Ok(relay) = relay else {
                // Its owner has left.
                return;
            };
            self.stand_in.answered(now);
            self.connected.insert(
                id,
                Connected {
                    relay,
                    status: waiting.status,
                    greeted: Some(greeted),
                    daemon: None,
                    opening: Some(first.len()),
                },
            );
        } else {
            waiting.told = first.len();
            waiting.since = None;
            self.waiting.insert(id, waiting);
        }
        self.outbound.push(Kind::Open, id, first);
        self.doubtful_from.get_or_insert(now + DOUBT);
    }

    /// What the daemon will answer the greeting of a connection, if that can be
    /// told without asking it.
    fn answer(&mut self, waiting: &Waiting, now: Instant) -> Option<(Vec<u8>, Greeted)> {
        let asked = waiting.asked.as_ref()?;
        if self.doubtful_from.is_some_and(|from| now >= from) {
            return None;
        }
        self.stand_in.answer(asked, now, |daemon| {
            self.connected
                .values()
                .any(|open| open.daemon == Some(daemon) && open.relay.flows())
        })
    }

    fn idle(&self) -> bool {
        self.waiting.is_empty() && self.connected.is_empty()
    }

    /// Reads what the device sent. Returns connections to send again
    /// elsewhere, as when the device's cagents was replaced.
    fn read(&mut self, device: &Device) -> io::Result<Vec<Waiting>> {
        let filled = fill(&mut self.link.output, &mut self.decoder.arriving)?;
        self.output_done = filled.ended;
        if filled.received {
            self.heard = Instant::now();
            self.doubtful_from = None;
        }
        let mut again = Vec::new();
        while let Some(mut frame) = self.decoder.next()? {
            if self.greeting != Greeting::Accepted {
                if let Err(error) = check_hello(&frame) {
                    if error.kind() == io::ErrorKind::Unsupported {
                        self.greeting = Greeting::Incompatible;
                    }
                    return Err(error);
                }
                self.greeting = Greeting::Accepted;
                self.status.reach(Reached::BridgeStarted);
                self.link.lifecycle.greeted();
                continue;
            }
            let id = frame.stream;
            match frame.kind {
                Kind::Opened | Kind::Refused if self.moved.remove(&id) => {
                    // Already closed here; the device ends its side.
                }
                Kind::Opened => {
                    // An older version doesn't say, and took nothing.
                    let taken = frame
                        .payload
                        .first_chunk()
                        .map(|&count| u32::from_be_bytes(count) as usize);
                    if let Some(connected) = self.connected.get_mut(&id) {
                        match (connected.opening.take(), taken) {
                            (Some(said), Some(taken)) if said == taken => {}
                            // The device has gone back to such a version.
                            (Some(_), None) => {
                                self.stand_in.doubt();
                                self.break_off(id);
                            }
                            _ => return Err(protocol("a stream opened with other than was said")),
                        }
                        continue;
                    }
                    let waiting = self
                        .waiting
                        .remove(&id)
                        .ok_or_else(|| protocol("an unknown stream opened"))?;
                    if taken.is_some_and(|taken| taken > waiting.told) {
                        return Err(protocol("a stream opened with more than was said"));
                    }
                    match Relay::opened(waiting.socket, taken.unwrap_or_default()) {
                        Ok(relay) => {
                            self.connected.insert(
                                id,
                                Connected {
                                    relay,
                                    status: waiting.status,
                                    // Only a device that takes what is said
                                    // while it opens a stream has its daemon
                                    // answered for.
                                    greeted: taken.and(waiting.asked).map(Greeted::new),
                                    daemon: None,
                                    opening: None,
                                },
                            );
                        }
                        Err(_) => self.outbound.push(Kind::Close, id, &[1]),
                    }
                }
                Kind::Refused => {
                    let refusal = Refusal::decode(&frame.payload);
                    let (socket, status) = match self.waiting.remove(&id) {
                        Some(waiting) if refusal == Refusal::Stale && !waiting.retried => {
                            self.retiring = true;
                            again.push(Waiting {
                                retried: true,
                                ..waiting
                            });
                            continue;
                        }
                        Some(waiting) => (waiting.socket, waiting.status),
                        // What its owner has asked since can't be sent again.
                        None => {
                            self.stand_in.doubt();
                            self.connected
                                .remove(&id)
                                .filter(|connected| connected.opening.is_some())
                                .map(|connected| (connected.relay.socket, connected.status))
                                .ok_or_else(|| protocol("an unknown stream refused"))?
                        }
                    };
                    let peer = self.link.diagnostics.peer_label(device);
                    fail(&socket, &status, refusal.failure(peer));
                }
                Kind::Data | Kind::Credit | Kind::Eof | Kind::Close => {
                    let Some(connected) = self.connected.get_mut(&id) else {
                        continue;
                    };
                    match frame.kind {
                        Kind::Data => {
                            connected
                                .status
                                .answered
                                .store(true, std::sync::atomic::Ordering::Release);
                            connected
                                .status
                                .awaiting
                                .store(false, std::sync::atomic::Ordering::Release);
                            if !connected.hear(&mut frame.payload, &mut self.stand_in) {
                                self.break_off(id);
                                continue;
                            }
                        }
                        // It wasn't the owner who ended it, so the daemon may
                        // have ended with it.
                        Kind::Eof | Kind::Close if !connected.relay.read_done => {
                            self.stand_in.doubt();
                        }
                        _ => {}
                    }
                    if connected.relay.apply(&frame, id, &mut self.outbound)? {
                        self.end_stream(id);
                    }
                }
                Kind::Pong => {
                    if self
                        .ping
                        .is_some_and(|ping| frame.payload == packed::ping(ping.token))
                    {
                        self.ping = None;
                    }
                }
                Kind::GoAway => self.retiring = true,
                _ => return Err(protocol("an unexpected frame from the device")),
            }
        }
        Ok(again)
    }

    fn end_stream(&mut self, id: u32) {
        if let Some(connected) = self.connected.remove(&id) {
            connected
                .status
                .awaiting
                .store(false, std::sync::atomic::Ordering::Release);
            if connected.opening.is_some() {
                self.moved.insert(id);
            }
        }
    }

    /// Ends a stream at both ends whose owner was told something here that
    /// turns out to be wrong.
    fn break_off(&mut self, id: u32) {
        if let Some(connected) = self.connected.get(&id) {
            reset(&connected.relay.socket);
        }
        self.outbound.push(Kind::Close, id, &[1]);
        self.end_stream(id);
    }

    /// Asks a session with streams to answer, and retires one that hasn't,
    /// or that has not reached the device in the time its link allows.
    /// Returns the connections it had yet to open, which reached no daemon
    /// and so can be opened on another session.
    ///
    /// With `prove` the session is asked at once, even without streams: a
    /// silent one lets go of its own only if the device answers here.
    fn keepalive(&mut self, now: Instant, token: u64, prove: bool) -> Keepalive {
        if let Some(ping) = self.ping
            && self.answer_by().is_some_and(|by| now >= by)
            && !self.retiring
        {
            let waited = now.saturating_duration_since(ping.sent);
            tracing::warn!(
                "the device did not answer within {waited:?}; new connections use another session"
            );
            return Keepalive {
                waiting: self.abandon(),
                unreached_started: None,
            };
        }
        if self.unreached(now) && !self.retiring {
            tracing::warn!(
                "the shared SSH connection did not reach the device in time; new connections use another"
            );
            return Keepalive {
                waiting: self.abandon(),
                unreached_started: Some(self.started),
            };
        }
        if self.greeting == Greeting::Accepted
            && self.ping.is_none()
            && (prove || (now >= self.next_ping && !self.idle()))
        {
            self.ask(now, token, PING_DEADLINE);
        }
        Keepalive {
            waiting: Vec::new(),
            unreached_started: None,
        }
    }

    fn ask(&mut self, now: Instant, token: u64, within: Duration) {
        self.outbound.push(Kind::Ping, 0, &packed::ping(token));
        self.ping = Some(Ping {
            token,
            sent: now,
            within,
        });
        self.next_ping = now + PING_INTERVAL;
        self.doubtful_from.get_or_insert(now + DOUBT);
    }

    /// Asks at once whether the link outlived this computer's sleep, in
    /// place of any question from before, whose time ran out unseen. One
    /// that takes no new streams still carries those it has, so it is asked
    /// too, but not once it has been silent for too long: asking again would
    /// only give it longer. One yet to reach the device has its own limit.
    fn woke(&mut self, now: Instant, token: u64) {
        let given_up = self.retiring && self.silent(now);
        if self.greeting == Greeting::Accepted && !given_up {
            self.ask(now, token, WAKE_DEADLINE);
        }
        self.doubtful_from = Some(now);
    }

    /// By when the device must answer the ping under way for new connections
    /// to go on using this session. Anything it has sent since says the
    /// link is alive, if slow, so it then has the whole of [`PING_DEADLINE`].
    fn answer_by(&self) -> Option<Instant> {
        self.ping.map(|ping| ping.sent + self.patience(ping))
    }

    fn patience(&self, ping: Ping) -> Duration {
        if self.heard > ping.sent {
            PING_DEADLINE
        } else {
            ping.within
        }
    }

    /// By when the session must reach the device, while it has yet to and
    /// its link sets a limit.
    fn reach_by(&self) -> Option<Instant> {
        if self.greeting != Greeting::Pending || self.status.reached().is_some() {
            return None;
        }
        self.link
            .lifecycle
            .reach_within()
            .map(|within| self.started + within)
    }

    /// Whether the session's time to reach the device ran out first.
    fn unreached(&self, now: Instant) -> bool {
        self.reach_by().is_some_and(|by| now >= by)
    }

    /// Retires a session that stopped answering, and returns the
    /// connections it had yet to open. Those already open stay, in case the
    /// link recovers, until [`Self::lets_go_at`].
    fn abandon(&mut self) -> Vec<Waiting> {
        self.retiring = true;
        self.link.lifecycle.unanswered();
        self.waiting
            .drain()
            .map(|(id, waiting)| {
                // Should the device answer after all, it closes the daemon
                // connection it opened for nobody.
                self.outbound.push(Kind::Close, id, &[0]);
                self.moved.insert(id);
                waiting
            })
            .collect()
    }

    /// When the device will have been silent for too long, while it has yet
    /// to answer a ping. Anything it sends counts, so a slow link that is
    /// still delivering is not silent. What this computer sends doesn't, since
    /// SSH takes that in long after a link has died; a link that needs this
    /// long to take one frame up looks silent too.
    fn silent_at(&self) -> Option<Instant> {
        self.ping
            .map(|ping| ping.sent.max(self.heard) + self.patience(ping))
    }

    fn silent(&self, now: Instant) -> bool {
        self.silent_at().is_some_and(|at| now >= at)
    }

    /// Whether this retired session has connections that the device no
    /// longer answers. One that is done at both ends needs no answer, only
    /// its owner to read the rest.
    fn strands(&self, now: Instant) -> bool {
        self.retiring && self.silent(now) && self.connected.values().any(|open| open.relay.shared())
    }

    /// Notes whether the device answers on one of the `newer` sessions since
    /// this one fell silent. What it said on them before proves nothing: the
    /// whole network may have paused.
    fn compare(&mut self, newer: &[Session], now: Instant) {
        let silent = self.silent_at().filter(|_| self.strands(now));
        self.outlived = silent.and_then(|silent| {
            self.outlived.or_else(|| {
                newer
                    .iter()
                    .any(|session| session.greeting == Greeting::Accepted && session.heard > silent)
                    .then_some(now)
            })
        });
    }

    /// When this session lets go of its connections, so that their owners
    /// connect again through the one the device answers on. SSH takes most of
    /// a minute to notice a link that died without a word, and until then
    /// they would show an old state as if it were current.
    fn lets_go_at(&self) -> Option<Instant> {
        self.outlived.map(|since| since + REPLACED_GRACE)
    }

    /// Close the stream before settling the carrier, without holding up
    /// other sessions while the peer exits.
    fn end(self) -> Ending {
        let Session {
            link,
            status,
            greeting,
            waiting,
            connected,
            retiring,
            ..
        } = self;
        let Link {
            input,
            output,
            lifecycle,
            ..
        } = link;
        drop(input);
        drop(output);
        Ending {
            lifecycle,
            deadline: Instant::now() + MASTER_EXIT_TIMEOUT,
            status,
            greeting,
            retiring,
            waiting: waiting.into_values().collect(),
            connected: connected.into_values().collect(),
        }
    }
}

/// Connections stay open until the carrier's diagnostics are recorded.
struct Ending {
    lifecycle: Box<dyn LinkLifecycle>,
    deadline: Instant,
    status: Arc<StreamStatus>,
    greeting: Greeting,
    retiring: bool,
    waiting: Vec<Waiting>,
    connected: Vec<Connected>,
}

impl Ending {
    fn settled(&mut self, now: Instant, cancelled: bool) -> bool {
        self.lifecycle.poll_end(now >= self.deadline || cancelled)
    }

    /// Records what the session said on each connection it carried, and
    /// ends them. Returns those to send elsewhere when the device has no
    /// multiplexing for this computer.
    fn finish(self, transport: &Transport) -> (Ended, Vec<Waiting>) {
        let failure = match self
            .lifecycle
            .finish(transport, &self.status, self.greeting)
        {
            LinkEnd::Legacy => {
                for connected in self.connected {
                    end_connected(connected, None);
                }
                return (Ended::Unsupported, self.waiting);
            }
            LinkEnd::Failed(failure) => failure,
        };
        // Connections already open lost their daemon with the session, and
        // say why as a stream of their own would have.
        for connected in self.connected {
            end_connected(connected, Some(&failure));
        }
        for waiting in self.waiting {
            fail(&waiting.socket, &waiting.status, failure.clone());
        }
        (Ended::Failed, Vec::new())
    }
}

fn end_connected(connected: Connected, failure: Option<&StreamFailure>) {
    if let Some(failure) = failure {
        let mut recorded = connected
            .status
            .failure
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if recorded.diagnostic.is_none() {
            recorded.diagnostic = failure.diagnostic.clone();
        }
    }
    connected
        .status
        .awaiting
        .store(false, std::sync::atomic::Ordering::Release);
    let _ = connected.relay.socket.shutdown(std::net::Shutdown::Both);
}

/// Wakes a loop that waits in `poll` as soon as this computer does.
///
/// The time `poll` waits stops with the computer, so a loop would otherwise
/// sit out the rest of its wait after a wake. Linux has timers on the clock
/// that doesn't stop, and one due during a sleep fires on waking. Elsewhere
/// the loop's own wait is cut to the same length instead.
struct WakeTimer {
    timer: Option<File>,
    armed: bool,
}

impl WakeTimer {
    fn new() -> Self {
        Self {
            timer: Self::create(),
            armed: false,
        }
    }

    #[cfg(target_os = "linux")]
    fn create() -> Option<File> {
        use std::os::fd::FromRawFd;
        // SAFETY: takes scalars only.
        let timer = unsafe {
            libc::timerfd_create(libc::CLOCK_BOOTTIME, libc::TFD_CLOEXEC | libc::TFD_NONBLOCK)
        };
        // SAFETY: the call returned a new descriptor that nothing else owns.
        (timer >= 0).then(|| unsafe { File::from_raw_fd(timer) })
    }

    #[cfg(not(target_os = "linux"))]
    fn create() -> Option<File> {
        None
    }

    /// Has the timer fire once [`SLEPT`] has passed, asleep or not, unless
    /// it is already to. Returns whether there is such a timer.
    #[cfg(target_os = "linux")]
    fn arm(&mut self) -> bool {
        let Some(timer) = &self.timer else {
            return false;
        };
        if !self.armed {
            // SAFETY: all zeros is a valid itimerspec, of a timer that is off.
            let mut due: libc::itimerspec = unsafe { std::mem::zeroed() };
            due.it_value.tv_sec = SLEPT.as_secs() as _;
            due.it_value.tv_nsec = SLEPT.subsec_nanos() as _;
            // SAFETY: the descriptor is this timer's, `due` is initialized,
            // and a null old value is allowed.
            self.armed =
                unsafe { libc::timerfd_settime(timer.as_raw_fd(), 0, &due, std::ptr::null_mut()) }
                    == 0;
        }
        self.armed
    }

    #[cfg(not(target_os = "linux"))]
    fn arm(&mut self) -> bool {
        false
    }

    fn pollfd(&self) -> libc::pollfd {
        pollfd(
            self.timer
                .as_ref()
                .filter(|_| self.armed)
                .map_or(-1, AsRawFd::as_raw_fd),
            libc::POLLIN,
        )
    }

    fn fired(&mut self) {
        if let Some(timer) = &mut self.timer {
            let _ = timer.read(&mut [0; 8]);
        }
        self.armed = false;
    }
}

/// The window's side of a transport: accepts daemon connections on
/// `listener` and carries them over sessions the carrier starts, or over
/// per-connection streams while the device has no multiplexing.
pub(super) fn run(
    listener: UnixListener,
    transport: Arc<Transport>,
    accept: impl FnMut(&UnixListener) -> io::Result<(UnixStream, std::os::unix::net::SocketAddr)>,
) {
    let mut watch = crate::process::clock::SleepWatch::new(SLEPT);
    run_noticing(listener, transport, accept, move || watch.slept());
}

/// [`run`], told by `slept` how long this computer slept since it last asked.
fn run_noticing(
    listener: UnixListener,
    transport: Arc<Transport>,
    mut accept: impl FnMut(&UnixListener) -> io::Result<(UnixStream, std::os::unix::net::SocketAddr)>,
    mut slept: impl FnMut() -> Option<Duration>,
) {
    let mut sessions: Vec<Session> = Vec::new();
    let mut ending: Vec<Ending> = Vec::new();
    let mut legacy: Vec<thread::JoinHandle<()>> = Vec::new();
    // Per-connection streams until then, after a device without
    // multiplexing; it is tried again in case the device was updated.
    let mut unsupported_until: Option<Instant> = None;
    let mut next_id: u32 = 1;
    let mut next_token: u64 = 1;
    let mut accept_backoff = Duration::ZERO;
    let mut accept_after: Option<Instant> = None;
    // Sessions that failed in a row, and when the next may start.
    let mut failures: u32 = 0;
    let mut start_after: Option<Instant> = None;
    // Since when the carrier has said to wait for another session's dial.
    let mut admitting: Option<AdmissionWait> = None;
    // When an unreached shared-master attempt started, so the fallback dial
    // uses only the remaining `CONNECT_TIMEOUT` budget.
    let mut unreached_join_started: Option<Instant> = None;
    let mut queued: VecDeque<Waiting> = VecDeque::new();
    // Those that have yet to say something, before they join the others.
    let mut wordless: Vec<Waiting> = Vec::new();
    // When the device may next be tried for the sake of connections on a
    // session that stopped answering.
    let mut replace_after: Option<Instant> = None;
    let mut wake_timer = WakeTimer::new();
    // When this computer woke, until an attempt to replace a session or word
    // from the device: the next such attempt is the first since the wake.
    let mut woken: Option<Instant> = None;

    let forward_legacy = |legacy: &mut Vec<thread::JoinHandle<()>>, stream: UnixStream| {
        let owned = transport.clone();
        if let Ok(worker) = thread::Builder::new()
            .name("cagents-device-connection".into())
            .spawn(move || {
                if let Err(error) = owned.carrier.forward_legacy(&owned, stream)
                    && !owned.cancelled.is_cancelled()
                {
                    tracing::warn!(device = owned.device.name, %error, "remote daemon connection ended; verify SSH access");
                }
            })
        {
            legacy.push(worker);
        }
    };

    while !transport.cancelled.is_cancelled() {
        let now = Instant::now();
        // One look for the whole link, whatever number of panes ride it.
        if let Some(slept) = slept() {
            tracing::info!(
                device = transport.device.name,
                ?slept,
                "this computer slept; checking its connection to the device"
            );
            for session in &mut sessions {
                session.woke(now, next_token);
                next_token += 1;
            }
            // An attempt from before says nothing of the network now.
            replace_after = None;
            woken = Some(now);
        }
        // The link outlived the sleep, so one that fails later did not end in it.
        if woken.is_some_and(|woke| sessions.iter().any(|session| session.heard > woke)) {
            woken = None;
        }
        legacy.retain(|worker| !worker.is_finished());
        if unsupported_until.is_some_and(|until| now >= until) {
            unsupported_until = None;
        }
        // Waits that have passed no longer hold anything back.
        if accept_after.is_some_and(|after| now >= after) {
            accept_after = None;
        }
        if start_after.is_some_and(|after| now >= after) {
            start_after = None;
        }
        if replace_after.is_some_and(|after| now >= after) {
            replace_after = None;
        }
        // Settled sessions report why their connections ended.
        let mut index = 0;
        while index < ending.len() {
            if !ending[index].settled(now, false) {
                index += 1;
                continue;
            }
            let session = ending.swap_remove(index);
            let counts = session.greeting != Greeting::Accepted && !session.retiring;
            match session.finish(&transport) {
                (Ended::Unsupported, waiting) => {
                    tracing::info!(
                        device = transport.device.name,
                        "the device's cagents has no multiplexing; using a stream per connection"
                    );
                    unsupported_until = Some(now + MULTIPLEX_RETRY);
                    queued.extend(waiting);
                }
                (Ended::Failed, _) if counts => {
                    failures = failures.saturating_add(1);
                    start_after = Some(now + session_backoff(failures));
                }
                (Ended::Failed, _) => {}
            }
        }
        let unproven = sessions
            .iter()
            .any(|session| session.strands(now) && session.outlived.is_none());
        for session in &mut sessions {
            let prove = unproven && !session.retiring;
            let outcome = session.keepalive(now, next_token, prove);
            if let Some(started) = outcome.unreached_started {
                unreached_join_started =
                    Some(unreached_join_started.map_or(started, |earlier| earlier.min(started)));
            }
            queued.extend(outcome.waiting);
            next_token += 1;
        }
        queued.extend(wordless.extract_if(.., |waiting| {
            now >= waiting.speaks_by || waiting.has_spoken()
        }));
        // Connections on a silent session need another, to find out whether
        // the device can still be reached, even when nothing else asks.
        let stranded = unsupported_until.is_none()
            && sessions.iter().all(|session| session.retiring)
            && sessions.iter().any(|session| session.strands(now));
        let mut replace = stranded && replace_after.is_none();
        if queued.is_empty() && !replace {
            admitting = None;
            unreached_join_started = None;
        }
        // Connections waiting for a session go to the newest that takes
        // them, starting one if none does.
        while !queued.is_empty() || replace {
            if unsupported_until.is_some() {
                let Some(waiting) = queued.pop_front() else {
                    break;
                };
                forward_legacy(&mut legacy, waiting.socket);
                continue;
            }
            if !sessions.last().is_some_and(|session| !session.retiring) {
                if start_after.is_some_and(|after| now < after) {
                    break;
                }
                // A probe for a silent session when nothing new is waiting is
                // unattended even on a bridge that may start the daemon.
                let unattended = transport.no_start || queued.is_empty();
                // An explicit connection joining a probe that was already
                // waiting must not inherit the probe's earlier start time and
                // be told down by a dial that began before it asked.
                if !unattended && admitting.is_some_and(|wait| wait.unattended) {
                    admitting = None;
                }
                // A connection asks once it has spoken, but has waited since it
                // was accepted: a dial begun in between answers it too.
                let since = admitting
                    .map(|wait| wait.since)
                    .or_else(|| queued.iter().filter_map(|waiting| waiting.since).min());
                let mut plan = match transport
                    .carrier
                    .admit(&transport.device, unattended, since)
                {
                    Admission::Start(plan) => {
                        admitting = None;
                        plan
                    }
                    Admission::Wait => {
                        admitting.get_or_insert_with(|| AdmissionWait {
                            since: since.unwrap_or_else(std::time::SystemTime::now),
                            unattended,
                        });
                        start_after = Some(now + DIAL_POLL);
                        break;
                    }
                    Admission::Down(reason, retry_after) => {
                        // Found down by a recent dial, here or in another
                        // process: say so at once rather than dial again.
                        admitting = None;
                        unreached_join_started = None;
                        replace = false;
                        replace_after = Some(now + REPLACE_RETRY);
                        let failure = StreamFailure {
                            unreachable: Some(reason),
                            down_until: Some(retry_after),
                            ..StreamFailure::default()
                        };
                        let carrier = transport.carrier.diagnostics();
                        for waiting in queued.drain(..) {
                            let _ = waiting.status.dial_failure_carrier.set(carrier);
                            fail(&waiting.socket, &waiting.status, failure.clone());
                        }
                        break;
                    }
                };
                if let Some(started) = unreached_join_started.take() {
                    plan.connect_timeout = Some(remaining_connect_timeout(
                        now.saturating_duration_since(started),
                    ));
                }
                replace = false;
                let retry = if woken.take().is_some() {
                    WAKE_RETRY
                } else {
                    REPLACE_RETRY
                };
                replace_after = Some(now + retry);
                match Session::start(&transport, plan) {
                    Ok(session) => sessions.push(session),
                    Err(start) => {
                        tracing::warn!(device = transport.device.name, error = %start.error, "could not start a session with the device");
                        let failure = start.failure(&transport.device);
                        for waiting in queued.drain(..) {
                            let _ = waiting.status.dial_failure_carrier.set(start.carrier);
                            fail(&waiting.socket, &waiting.status, failure.clone());
                        }
                        failures = failures.saturating_add(1);
                        start_after = Some(now + session_backoff(failures));
                        break;
                    }
                }
            }
            let session = sessions.last_mut().unwrap();
            let Some(waiting) = queued.pop_front() else {
                break;
            };
            let id = next_id;
            next_id = next_id.wrapping_add(1).max(1);
            session.open(id, waiting, now);
        }
        for session in &mut sessions {
            let _ = session.outbound.flush(&mut session.link.input);
        }

        // Only a session with connections has anyone waiting on a wake.
        let carrying = sessions.iter().any(|session| !session.idle());
        let timed = carrying && wake_timer.arm();

        // Build what to wait for.
        let mut descriptors = vec![
            pollfd(
                if accept_after.is_some_and(|after| now < after) {
                    -1
                } else {
                    listener.as_raw_fd()
                },
                libc::POLLIN,
            ),
            pollfd(transport.cancelled.reader.as_raw_fd(), libc::POLLIN),
            wake_timer.pollfd(),
        ];
        let fixed = descriptors.len();
        let mut layout: Vec<(usize, Slot)> = Vec::new();
        for (index, session) in sessions.iter().enumerate() {
            descriptors.push(pollfd(
                if session.output_done {
                    -1
                } else {
                    session.link.output.as_raw_fd()
                },
                libc::POLLIN,
            ));
            layout.push((index, Slot::Output));
            descriptors.push(pollfd(
                if session.outbound.is_empty() {
                    -1
                } else {
                    session.link.input.as_raw_fd()
                },
                libc::POLLOUT,
            ));
            layout.push((index, Slot::Input));
            for (&id, connected) in &session.connected {
                descriptors.push(connected.relay.pollfd(&session.outbound));
                layout.push((index, Slot::Stream(id)));
            }
        }
        descriptors.extend(
            wordless
                .iter()
                .map(|waiting| pollfd(waiting.socket.as_raw_fd(), libc::POLLIN)),
        );
        // Only what is still ahead: a deadline that has passed would wake
        // this at once, over and over.
        let mut wake = accept_after
            .into_iter()
            .chain(wordless.iter().map(|waiting| waiting.speaks_by))
            .chain(start_after.filter(|_| !queued.is_empty() || replace))
            .chain(replace_after.filter(|_| stranded))
            .chain(
                sessions
                    .iter()
                    .filter(|session| {
                        session.greeting == Greeting::Accepted
                            && (session.ping.is_some() || !session.idle())
                    })
                    .filter_map(|session| match session.ping {
                        None => Some(session.next_ping),
                        Some(_) if session.retiring => session.silent_at().filter(|&at| at > now),
                        Some(_) => session.answer_by(),
                    }),
            )
            // A session that has yet to reach the device, by when it must.
            .chain(
                sessions
                    .iter()
                    .filter(|session| !session.retiring)
                    .filter_map(Session::reach_by),
            )
            // An outlived session, by when it lets its connections go.
            .chain(sessions.iter().filter_map(Session::lets_go_at))
            .chain((carrying && !timed).then(|| now + SLEPT))
            // Recheck carriers that are still settling shortly.
            .chain(
                ending
                    .iter()
                    .map(|session| session.deadline.min(now + Duration::from_millis(20))),
            )
            .min();
        if (!queued.is_empty() || replace) && wake.is_none() {
            wake = Some(now + Duration::from_millis(50));
        }
        if poll(
            &mut descriptors,
            wake.map(|wake| wake.saturating_duration_since(now)),
        )
        .is_err()
        {
            break;
        }
        if transport.cancelled.is_cancelled() {
            break;
        }

        if descriptors[2].revents != 0 {
            wake_timer.fired();
        }

        // New connections.
        if descriptors[0].revents != 0 {
            loop {
                match accept(&listener) {
                    Ok((stream, _)) => {
                        accept_backoff = Duration::ZERO;
                        accept_after = None;
                        #[cfg(feature = "ui")]
                        crate::diagnostics::ui_trace_log::device_connection();
                        if unsupported_until.is_some() {
                            forward_legacy(&mut legacy, stream);
                            continue;
                        }
                        let status =
                            transport.begin_stream(None, false, transport.carrier.diagnostics());
                        wordless.push(Waiting::new(stream, status));
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) if transient_accept_error(&error) => {
                        if accept_backoff.is_zero() {
                            tracing::warn!(device = transport.device.name, %error, "the device bridge could not accept a connection; retrying");
                        }
                        record_bridge_error(&transport, &error);
                        accept_backoff = (accept_backoff * 2)
                            .clamp(Duration::from_millis(10), ACCEPT_BACKOFF_LIMIT);
                        accept_after = Some(Instant::now() + accept_backoff);
                        break;
                    }
                    Err(error) => {
                        tracing::warn!(device = transport.device.name, %error, "the device bridge stopped accepting connections; the next connection starts another");
                        record_bridge_error(&transport, &error);
                        transport.cancelled.cancel();
                        break;
                    }
                }
            }
        }

        // Session pipes and streams.
        let mut ended = HashSet::new();
        for (position, (index, slot)) in layout.iter().enumerate() {
            let revents = descriptors[fixed + position].revents;
            if revents == 0 || ended.contains(index) {
                continue;
            }
            let session = &mut sessions[*index];
            match slot {
                Slot::Input => {
                    if session.outbound.flush(&mut session.link.input).is_err() {
                        ended.insert(*index);
                    }
                }
                Slot::Output => match session.read(&transport.device) {
                    Ok(again) => {
                        if session.greeting == Greeting::Accepted {
                            failures = 0;
                            start_after = None;
                            unreached_join_started = None;
                        }
                        queued.extend(again);
                        if session.output_done {
                            ended.insert(*index);
                        }
                    }
                    Err(error) => {
                        tracing::warn!(device = transport.device.name, %error, "the device session failed");
                        ended.insert(*index);
                    }
                },
                Slot::Stream(id) => {
                    if let Some(connected) = session.connected.get_mut(id)
                        && let Pumped::Ended =
                            connected.relay.pump(*id, revents, &mut session.outbound)
                    {
                        session.end_stream(*id);
                    }
                }
            }
        }
        // A retiring session ends once nothing uses it, or once another
        // reaches the device that it no longer does.
        let now = Instant::now();
        for index in 0..sessions.len() {
            let (older, newer) = sessions.split_at_mut(index + 1);
            let session = &mut older[index];
            session.compare(newer, now);
            if session.retiring && session.idle() {
                ended.insert(index);
            } else if session.lets_go_at().is_some_and(|at| now >= at) {
                tracing::info!(
                    device = transport.device.name,
                    "the device answers on another session; ending the connections of the silent one"
                );
                ended.insert(index);
            }
        }
        let mut index = sessions.len();
        while index > 0 {
            index -= 1;
            if !ended.contains(&index) {
                continue;
            }
            ending.push(sessions.remove(index).end());
        }
    }
    transport.cancelled.cancel();
    drop(listener);
    for mut session in sessions.into_iter().map(Session::end).chain(ending) {
        session.settled(Instant::now(), true);
        session.finish(&transport);
    }
    let deadline = Instant::now() + MASTER_EXIT_TIMEOUT;
    for worker in legacy {
        join_bounded(worker, deadline.saturating_duration_since(Instant::now()));
    }
}

/// What one polled descriptor of a session is.
enum Slot {
    /// What the device sends.
    Output,
    /// What this computer sends it.
    Input,
    Stream(u32),
}

/// How long after `failures` sessions in a row failed to start the next may.
fn session_backoff(failures: u32) -> Duration {
    Duration::from_millis(250)
        .saturating_mul(1 << failures.saturating_sub(1).min(5))
        .min(Duration::from_secs(1))
}

#[cfg(test)]
mod tests;
