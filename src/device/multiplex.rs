//! Every daemon connection a process makes to a device over one SSH session.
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
use super::*;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::File,
    io::{Read, Write},
    os::fd::OwnedFd,
    sync::mpsc,
};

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
/// SSH takes them.
const OUTBOUND_LIMIT: usize = 1024 * 1024;
/// How often a session with streams is asked to answer, and how long it may
/// take before no new stream is given to it.
const PING_INTERVAL: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 10 });
const PING_DEADLINE: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 10 });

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
    /// The device's cagents was replaced since this session started; a new
    /// session runs the new one.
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

    fn decode(payload: &[u8]) -> io::Result<Self> {
        Ok(match payload.first() {
            Some(1) => Self::Absent,
            Some(2) => Self::Transitioning {
                reservation_only: false,
            },
            Some(3) => Self::Transitioning {
                reservation_only: true,
            },
            Some(4) => Self::Stale,
            Some(5) => Self::Failed(String::from_utf8_lossy(&payload[1..]).into_owned()),
            _ => return Err(protocol("an unknown refusal")),
        })
    }

    /// What the window records for a stream the device refused, as it did
    /// from the per-connection bridge's exit and receipts.
    fn failure(&self, device: &Device) -> StreamFailure {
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
                diagnostic: Some(format!("cagents on {} was replaced", device.host)),
                ..StreamFailure::default()
            },
            Self::Failed(text) => StreamFailure {
                diagnostic: Some(format!(
                    "{} could not open a daemon connection: {text}",
                    device.host
                )),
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

    fn next(&mut self) -> io::Result<Option<Frame>> {
        let available = &self.buffer[self.start..];
        if available.len() < HEADER {
            self.compact();
            return Ok(None);
        }
        let kind = Kind::from_u8(available[0]).ok_or_else(|| protocol("an unknown frame"))?;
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
        Ok(Some(Frame {
            kind,
            stream,
            payload,
        }))
    }

    fn compact(&mut self) {
        if self.start > 0 {
            self.buffer.drain(..self.start);
            self.start = 0;
        }
    }
}

/// Framed bytes waiting for the session's pipe.
#[derive(Default)]
struct Outbound {
    bytes: VecDeque<u8>,
}

impl Outbound {
    fn push(&mut self, kind: Kind, stream: u32, payload: &[u8]) {
        debug_assert!(payload.len() <= MAX_PAYLOAD);
        self.bytes.push_back(kind as u8);
        self.bytes.extend(stream.to_be_bytes());
        self.bytes.extend((payload.len() as u32).to_be_bytes());
        self.bytes.extend(payload);
    }

    fn full(&self) -> bool {
        self.bytes.len() >= OUTBOUND_LIMIT
    }

    /// Writes what the pipe takes now.
    fn flush(&mut self, writer: &mut File) -> io::Result<()> {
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
        Ok(())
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

    fn receive(&mut self, payload: &[u8]) -> io::Result<()> {
        if self.inbound.len() + payload.len() > WINDOW {
            return Err(protocol("a stream sent beyond its credit"));
        }
        self.inbound.extend(payload);
        Ok(())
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
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(error) => return Err(error),
            }
        }
        self.write_ready(stream, outbound)?;
        Ok(self.read_done && self.write_done)
    }

    fn write_ready(&mut self, stream: u32, outbound: &mut Outbound) -> io::Result<()> {
        while !self.inbound.is_empty() {
            let (front, _) = self.inbound.as_slices();
            match (&self.socket).write(front) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(written) => {
                    self.inbound.drain(..written);
                    self.consumed += written;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => return Err(error),
            }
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
            Kind::Close => {
                if frame.payload.first() == Some(&1) {
                    reset(&self.socket);
                }
                let _ = self.socket.shutdown(std::net::Shutdown::Both);
                return Ok(true);
            }
            _ => return Err(protocol("an unexpected stream frame")),
        }
        Ok(self.read_done && self.write_done)
    }
}

/// Ends `socket` with a reset, as the connection the other side lost did.
fn reset(socket: &UnixStream) {
    // Unix sockets have no reset; a closed one reads as EOF. Shutting both
    // directions is the nearest, and the reader sees the end at once.
    let _ = socket.shutdown(std::net::Shutdown::Both);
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

/// Reads what the pipe has into `decoder`. Returns whether it ended.
fn fill(reader: &mut File, decoder: &mut Decoder) -> io::Result<bool> {
    let mut buffer = [0u8; 64 * 1024];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => return Ok(true),
            Ok(count) => decoder.extend(&buffer[..count]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(false),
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
        || frame.payload.len() != HELLO.len() + 2
        || &frame.payload[..HELLO.len()] != HELLO
    {
        return Err(protocol("the other side did not say hello"));
    }
    let version = u16::from_be_bytes(frame.payload[HELLO.len()..].try_into().unwrap());
    if version != VERSION {
        return Err(protocol(&format!("version {version}, not {VERSION}")));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// The device side: `cagents daemon bridge --multiplex`.

/// Serves one session on stdin and stdout until this computer's side ends
/// it. `open` connects one stream to the daemon, and may wait for it to
/// start; `stale` says whether the installed cagents is no longer this one.
pub(super) fn serve(
    mut input: File,
    mut output: File,
    open: Arc<dyn Fn() -> Result<UnixStream, Refusal> + Send + Sync>,
    stale: impl Fn() -> bool,
) -> io::Result<()> {
    nonblocking(&input)?;
    nonblocking(&output)?;
    let (wake_reader, wake_writer) = UnixStream::pair()?;
    wake_reader.set_nonblocking(true)?;
    let (opened_sender, opened) = mpsc::channel::<(u32, Result<UnixStream, Refusal>)>();
    let mut decoder = Decoder::default();
    let mut outbound = Outbound::default();
    outbound.push(Kind::Hello, 0, &hello());
    let mut greeted = false;
    let mut relays: HashMap<u32, Relay> = HashMap::new();
    // Streams being opened, and those the window gave up on meanwhile.
    let mut opening: HashSet<u32> = HashSet::new();
    let mut abandoned: HashSet<u32> = HashSet::new();
    let mut gone_away = false;
    let mut input_done = false;
    loop {
        outbound.flush(&mut output)?;
        if input_done && outbound.bytes.is_empty() {
            return Ok(());
        }
        let ids = relays.keys().copied().collect::<Vec<_>>();
        let mut descriptors = vec![
            pollfd(
                if input_done { -1 } else { input.as_raw_fd() },
                libc::POLLIN,
            ),
            pollfd(
                output.as_raw_fd(),
                if outbound.bytes.is_empty() {
                    0
                } else {
                    libc::POLLOUT
                },
            ),
            pollfd(wake_reader.as_raw_fd(), libc::POLLIN),
        ];
        descriptors.extend(
            ids.iter()
                .map(|id| pollfd(relays[id].socket.as_raw_fd(), relays[id].events(&outbound))),
        );
        poll(&mut descriptors, None)?;
        if descriptors[1].revents & (libc::POLLERR | libc::POLLHUP) != 0
            && outbound.bytes.is_empty()
        {
            // This computer stopped reading: the session is over.
            return Ok(());
        }
        if descriptors[0].revents != 0 {
            input_done = fill(&mut input, &mut decoder)?;
            while let Some(frame) = decoder.next()? {
                if !greeted {
                    check_hello(&frame)?;
                    greeted = true;
                    continue;
                }
                match frame.kind {
                    Kind::Open => {
                        if relays.contains_key(&frame.stream) || !opening.insert(frame.stream) {
                            return Err(protocol("a stream opened twice"));
                        }
                        abandoned.remove(&frame.stream);
                        if stale() {
                            opening.remove(&frame.stream);
                            outbound.push(Kind::Refused, frame.stream, &Refusal::Stale.encode());
                            if !gone_away {
                                gone_away = true;
                                outbound.push(Kind::GoAway, 0, &[]);
                            }
                            continue;
                        }
                        let (open, sender, wake, stream) = (
                            open.clone(),
                            opened_sender.clone(),
                            wake_writer.try_clone()?,
                            frame.stream,
                        );
                        // Each open on its own, since one may wait for the
                        // daemon to start.
                        thread::Builder::new()
                            .name("cagents-bridge-open".into())
                            .spawn(move || {
                                let _ = sender.send((stream, open()));
                                let _ = (&wake).write(&[1]);
                            })?;
                    }
                    Kind::Ping => outbound.push(Kind::Pong, 0, &frame.payload),
                    Kind::Data | Kind::Credit | Kind::Eof | Kind::Close => {
                        if let Some(relay) = relays.get_mut(&frame.stream) {
                            if relay.apply(&frame, frame.stream, &mut outbound)? {
                                relays.remove(&frame.stream);
                            }
                        } else if frame.kind == Kind::Close && opening.contains(&frame.stream) {
                            abandoned.insert(frame.stream);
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
        if descriptors[2].revents != 0 {
            let mut drained = [0u8; 64];
            while matches!((&wake_reader).read(&mut drained), Ok(count) if count > 0) {}
            while let Ok((stream, result)) = opened.try_recv() {
                opening.remove(&stream);
                if abandoned.remove(&stream) {
                    continue;
                }
                match result.and_then(|socket| {
                    Relay::new(socket).map_err(|error| Refusal::Failed(error.to_string()))
                }) {
                    Ok(relay) => {
                        relays.insert(stream, relay);
                        outbound.push(Kind::Opened, stream, &[]);
                    }
                    Err(refusal) => outbound.push(Kind::Refused, stream, &refusal.encode()),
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

/// The device side's session, from `cagents daemon bridge --multiplex`.
pub fn serve_stdio() -> io::Result<()> {
    bridge_preflight()?;
    let executable = std::env::current_exe()?;
    let identity = |path: &Path| {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(path).map(|metadata| (metadata.dev(), metadata.ino()))
    };
    let installed = identity(&executable)?;
    let input = File::from(io::stdin().as_fd().try_clone_to_owned()?);
    // stdout carries frames only; nothing else in this process writes it.
    let output = File::from(io::stdout().as_fd().try_clone_to_owned()?);
    serve(
        input,
        output,
        Arc::new(|| {
            connect_bridged_daemon().map_err(|error| {
                if daemon_absent(&error) {
                    Refusal::Absent
                } else if let Some(transition) = error
                    .get_ref()
                    .and_then(|cause| cause.downcast_ref::<DaemonTransitioning>())
                {
                    Refusal::Transitioning {
                        reservation_only: transition.reservation_only,
                    }
                } else {
                    Refusal::Failed(error.to_string())
                }
            })
        }),
        move || identity(&executable).map_or(true, |current| current != installed),
    )
}

// ---------------------------------------------------------------------------
// This computer's side.

/// What one session runs over: the device's stdin and stdout, and SSH's
/// stderr, with the SSH process when there is one.
pub(super) struct Link {
    pub(super) input: File,
    pub(super) output: File,
    pub(super) stderr: File,
    pub(super) child: Option<std::process::Child>,
}

/// How a transport starts a session; tests give it one of their own.
pub(super) type Connect = dyn Fn(&Transport) -> io::Result<Link> + Send + Sync;

/// The SSH session for `transport`, running the device's multiplexing bridge.
pub(super) fn ssh_link(transport: &Transport) -> io::Result<Link> {
    let arguments = if transport.no_start {
        "--no-start daemon bridge --multiplex"
    } else {
        "daemon bridge --multiplex"
    };
    let mut child = ssh(None)
        .args(["--", &transport.device.host])
        .arg(remote_cli_command(&transport.device.executable, arguments))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let owned = |fd: Option<OwnedFd>| {
        fd.map(File::from)
            .ok_or_else(|| io::Error::other("SSH pipe unavailable"))
    };
    Ok(Link {
        input: owned(child.stdin.take().map(OwnedFd::from))?,
        output: owned(child.stdout.take().map(OwnedFd::from))?,
        stderr: owned(child.stderr.take().map(OwnedFd::from))?,
        child: Some(child),
    })
}

/// A connection the window accepted, waiting for the device to open it.
struct Waiting {
    socket: UnixStream,
    status: Arc<StreamStatus>,
    /// Already sent again once, after a session that had gone stale.
    retried: bool,
}

struct Connected {
    relay: Relay,
    status: Arc<StreamStatus>,
}

struct Session {
    link: Link,
    decoder: Decoder,
    outbound: Outbound,
    /// What SSH and the device said on stderr, and how far it got.
    status: Arc<StreamStatus>,
    stop_diagnostics: Arc<Cancellation>,
    diagnostics: Option<thread::JoinHandle<ForwardingDiagnostics>>,
    greeted: bool,
    waiting: HashMap<u32, Waiting>,
    connected: HashMap<u32, Connected>,
    /// The device asked for no new streams, or stopped answering pings.
    retiring: bool,
    ping: Option<(u64, Instant)>,
    next_ping: Instant,
    output_done: bool,
}

/// Why a session's waiting connections go elsewhere when it ends.
enum Ended {
    /// The device's cagents has no multiplexing: they go to per-connection
    /// streams.
    Unsupported,
    Failed,
}

impl Session {
    fn start(transport: &Arc<Transport>, connect: &Connect) -> io::Result<Self> {
        let mut link = connect(transport)?;
        nonblocking(&link.input)?;
        nonblocking(&link.output)?;
        nonblocking(&link.stderr)?;
        let status = Arc::new(StreamStatus::new(None, false));
        let stop = Arc::new(Cancellation::new()?);
        let stderr = link.stderr.try_clone()?;
        let (diagnostics_stop, diagnostics_status) = (stop.clone(), status.clone());
        let diagnostics = thread::Builder::new()
            .name("cagents-device-stderr".into())
            .spawn(move || capture_diagnostics(stderr, &diagnostics_stop, &diagnostics_status))?;
        let mut outbound = Outbound::default();
        outbound.push(Kind::Hello, 0, &hello());
        let _ = outbound.flush(&mut link.input);
        Ok(Self {
            link,
            decoder: Decoder::default(),
            outbound,
            status,
            stop_diagnostics: stop,
            diagnostics: Some(diagnostics),
            greeted: false,
            waiting: HashMap::new(),
            connected: HashMap::new(),
            retiring: false,
            ping: None,
            next_ping: Instant::now() + PING_INTERVAL,
            output_done: false,
        })
    }

    fn open(&mut self, id: u32, waiting: Waiting) {
        // The stream got as far as its session has.
        let _ = waiting.status.session.set(self.status.clone());
        self.outbound.push(Kind::Open, id, &[]);
        self.waiting.insert(id, waiting);
    }

    fn idle(&self) -> bool {
        self.waiting.is_empty() && self.connected.is_empty()
    }

    /// Reads what the device sent. Returns connections to send again
    /// elsewhere, as when the device's cagents was replaced.
    fn read(&mut self, device: &Device) -> io::Result<Vec<Waiting>> {
        self.output_done = fill(&mut self.link.output, &mut self.decoder)?;
        let mut again = Vec::new();
        while let Some(frame) = self.decoder.next()? {
            if !self.greeted {
                check_hello(&frame)?;
                self.greeted = true;
                self.status.reach(Reached::BridgeStarted);
                continue;
            }
            let id = frame.stream;
            match frame.kind {
                Kind::Opened => {
                    let waiting = self
                        .waiting
                        .remove(&id)
                        .ok_or_else(|| protocol("an unknown stream opened"))?;
                    match Relay::new(waiting.socket) {
                        Ok(relay) => {
                            self.connected.insert(
                                id,
                                Connected {
                                    relay,
                                    status: waiting.status,
                                },
                            );
                        }
                        Err(_) => self.outbound.push(Kind::Close, id, &[1]),
                    }
                }
                Kind::Refused => {
                    let refusal = Refusal::decode(&frame.payload)?;
                    let waiting = self
                        .waiting
                        .remove(&id)
                        .ok_or_else(|| protocol("an unknown stream refused"))?;
                    if refusal == Refusal::Stale && !waiting.retried {
                        self.retiring = true;
                        again.push(Waiting {
                            retried: true,
                            ..waiting
                        });
                        continue;
                    }
                    // Recorded before the caller sees the end, so it can
                    // tell an absent daemon from a lost connection.
                    *waiting
                        .status
                        .failure
                        .lock()
                        .unwrap_or_else(|p| p.into_inner()) = refusal.failure(device);
                    waiting
                        .status
                        .awaiting
                        .store(false, std::sync::atomic::Ordering::Release);
                    let _ = waiting.socket.shutdown(std::net::Shutdown::Both);
                }
                Kind::Data | Kind::Credit | Kind::Eof | Kind::Close => {
                    let Some(connected) = self.connected.get_mut(&id) else {
                        continue;
                    };
                    if frame.kind == Kind::Data {
                        connected
                            .status
                            .answered
                            .store(true, std::sync::atomic::Ordering::Release);
                        connected
                            .status
                            .awaiting
                            .store(false, std::sync::atomic::Ordering::Release);
                    }
                    if connected.relay.apply(&frame, id, &mut self.outbound)? {
                        self.end_stream(id);
                    }
                }
                Kind::Pong => {
                    if self
                        .ping
                        .is_some_and(|(token, _)| frame.payload == token.to_be_bytes())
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
        }
    }

    /// Asks a session with streams to answer, and retires one that hasn't.
    /// Returns the connections it had yet to open, which reached no daemon
    /// and so can be opened on another session.
    fn keepalive(&mut self, now: Instant, token: u64) -> Vec<Waiting> {
        if let Some((_, sent)) = self.ping
            && now >= sent + PING_DEADLINE
            && !self.retiring
        {
            self.retiring = true;
            tracing::warn!(
                "the device did not answer within {PING_DEADLINE:?}; new connections use another session"
            );
            return self.waiting.drain().map(|(_, waiting)| waiting).collect();
        }
        if self.greeted && self.ping.is_none() && now >= self.next_ping && !self.idle() {
            self.outbound.push(Kind::Ping, 0, &token.to_be_bytes());
            self.ping = Some((token, now));
            self.next_ping = now + PING_INTERVAL;
        }
        Vec::new()
    }

    /// Ends the session: waits briefly for SSH to exit, and records what it
    /// said on every connection still waiting for the device. Returns those
    /// to send elsewhere when the device has no multiplexing.
    fn finish(mut self, transport: &Transport) -> (Ended, Vec<Waiting>) {
        let _ = self.link.input.flush();
        drop(self.link.input);
        let status = self.link.child.as_mut().and_then(|child| {
            let deadline = Instant::now() + MASTER_EXIT_TIMEOUT;
            loop {
                match child.try_wait() {
                    Ok(Some(status)) => break Some(status),
                    Ok(None)
                        if Instant::now() < deadline && !transport.cancelled.is_cancelled() =>
                    {
                        thread::sleep(Duration::from_millis(5));
                    }
                    _ => {
                        let _ = child.kill();
                        break child.wait().ok();
                    }
                }
            }
        });
        self.stop_diagnostics.cancel();
        let detail = self
            .diagnostics
            .take()
            .and_then(|worker| worker.join().ok())
            .unwrap_or_default();
        for (_, connected) in self.connected.drain() {
            let _ = connected.relay.socket.shutdown(std::net::Shutdown::Both);
            connected
                .status
                .awaiting
                .store(false, std::sync::atomic::Ordering::Release);
        }
        let waiting = self
            .waiting
            .drain()
            .map(|(_, waiting)| waiting)
            .collect::<Vec<_>>();
        if transport.cancelled.is_cancelled() {
            return (Ended::Failed, Vec::new());
        }
        let unsupported = unsupported(status, &detail, self.greeted);
        if unsupported {
            return (Ended::Unsupported, waiting);
        }
        let failure = session_failure(transport, &self.status, status, &detail, self.greeted);
        for waiting in waiting {
            *waiting
                .status
                .failure
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = failure.clone();
            waiting
                .status
                .awaiting
                .store(false, std::sync::atomic::Ordering::Release);
            let _ = waiting.socket.shutdown(std::net::Shutdown::Both);
        }
        (Ended::Failed, Vec::new())
    }
}

/// Whether a session ended because the device's cagents knows no
/// multiplexing: clap refuses `--multiplex`, or `--no-start` before it.
fn unsupported(
    exit: Option<std::process::ExitStatus>,
    detail: &ForwardingDiagnostics,
    greeted: bool,
) -> bool {
    !greeted
        && exit.is_some_and(|exit| exit.code() == Some(2))
        && detail.text.lines().chain(detail.tail.lines()).any(|line| {
            let line = line.trim_start();
            line.starts_with("error: unexpected argument '--multiplex'")
                || line.starts_with("error: unexpected argument '--no-start'")
        })
}

/// What a session that ended said, as the per-connection stream's exit and
/// stderr would have.
fn session_failure(
    transport: &Transport,
    status: &StreamStatus,
    exit: Option<std::process::ExitStatus>,
    detail: &ForwardingDiagnostics,
    greeted: bool,
) -> StreamFailure {
    let host = &transport.device.host;
    let unreachable = (exit.is_some_and(|exit| exit.code() == Some(255))
        && !greeted
        && status.reached().is_none())
    .then(|| ssh_reason(&detail.tail))
    .flatten();
    let diagnostic = match exit {
        Some(exit) if detail.text.is_empty() => format!("SSH to {host} exited {exit}"),
        Some(exit) => format!("SSH to {host} exited {exit}: {}", detail.text),
        None if detail.text.is_empty() => format!("the session with {host} ended"),
        None => format!("the session with {host} ended: {}", detail.text),
    };
    StreamFailure {
        unreachable,
        diagnostic: Some(diagnostic),
        ..StreamFailure::default()
    }
}

/// The window's side of a transport: accepts daemon connections on
/// `listener` and carries them over sessions `connect` starts, or over
/// per-connection streams while the device has no multiplexing.
pub(super) fn run(
    listener: UnixListener,
    transport: Arc<Transport>,
    connect: Arc<Connect>,
    mut accept: impl FnMut(&UnixListener) -> io::Result<(UnixStream, std::os::unix::net::SocketAddr)>,
) {
    let mut sessions: Vec<Session> = Vec::new();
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
    let mut queued: VecDeque<Waiting> = VecDeque::new();

    let forward_legacy = |legacy: &mut Vec<thread::JoinHandle<()>>, stream: UnixStream| {
        let owned = transport.clone();
        if let Ok(worker) = thread::Builder::new()
            .name("cagents-device-connection".into())
            .spawn(move || {
                if let Err(error) = forward(&owned, stream)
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
        legacy.retain(|worker| !worker.is_finished());
        if unsupported_until.is_some_and(|until| now >= until) {
            unsupported_until = None;
        }
        for session in &mut sessions {
            queued.extend(session.keepalive(now, next_token));
            next_token += 1;
        }
        // Connections waiting for a session go to the newest that takes
        // them, starting one if none does.
        while !queued.is_empty() {
            if unsupported_until.is_some() {
                let waiting = queued.pop_front().unwrap();
                forward_legacy(&mut legacy, waiting.socket);
                continue;
            }
            if !sessions.last().is_some_and(|session| !session.retiring) {
                if start_after.is_some_and(|after| now < after) {
                    break;
                }
                match Session::start(&transport, &*connect) {
                    Ok(session) => sessions.push(session),
                    Err(error) => {
                        tracing::warn!(device = transport.device.name, %error, "could not start SSH to the device");
                        let status = transport.begin_stream(None, false);
                        status
                            .failure
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .diagnostic = Some(format!(
                            "Could not start SSH to {}: {error}",
                            transport.device.host
                        ));
                        status
                            .awaiting
                            .store(false, std::sync::atomic::Ordering::Release);
                        for waiting in queued.drain(..) {
                            let _ = waiting.socket.shutdown(std::net::Shutdown::Both);
                        }
                        failures = failures.saturating_add(1);
                        start_after = Some(now + session_backoff(failures));
                        break;
                    }
                }
            }
            let session = sessions.last_mut().unwrap();
            let waiting = queued.pop_front().unwrap();
            let id = next_id;
            next_id = next_id.wrapping_add(1).max(1);
            session.open(id, waiting);
        }
        for session in &mut sessions {
            let _ = session.outbound.flush(&mut session.link.input);
        }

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
        ];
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
                if session.outbound.bytes.is_empty() {
                    -1
                } else {
                    session.link.input.as_raw_fd()
                },
                libc::POLLOUT,
            ));
            layout.push((index, Slot::Input));
            for (&id, connected) in &session.connected {
                descriptors.push(pollfd(
                    connected.relay.socket.as_raw_fd(),
                    connected.relay.events(&session.outbound),
                ));
                layout.push((index, Slot::Stream(id)));
            }
        }
        let mut wake = [accept_after, start_after]
            .into_iter()
            .flatten()
            .chain(
                sessions
                    .iter()
                    .filter(|session| !session.idle())
                    .map(|session| {
                        session
                            .ping
                            .map_or(session.next_ping, |(_, sent)| sent + PING_DEADLINE)
                    }),
            )
            .min();
        if !queued.is_empty() && wake.is_none() {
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

        // New connections.
        if descriptors[0].revents != 0 {
            loop {
                match accept(&listener) {
                    Ok((stream, _)) => {
                        accept_backoff = Duration::ZERO;
                        accept_after = None;
                        if unsupported_until.is_some() {
                            forward_legacy(&mut legacy, stream);
                            continue;
                        }
                        let status = transport.begin_stream(None, false);
                        queued.push_back(Waiting {
                            socket: stream,
                            status,
                            retried: false,
                        });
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
            let revents = descriptors[2 + position].revents;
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
                        if session.greeted {
                            failures = 0;
                            start_after = None;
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
        // A retiring session ends once nothing uses it.
        for (index, session) in sessions.iter().enumerate() {
            if session.retiring && session.idle() {
                ended.insert(index);
            }
        }
        let mut index = sessions.len();
        while index > 0 {
            index -= 1;
            if !ended.contains(&index) {
                continue;
            }
            let session = sessions.remove(index);
            let greeted = session.greeted;
            let retired = session.retiring;
            match session.finish(&transport) {
                (Ended::Unsupported, waiting) => {
                    tracing::info!(
                        device = transport.device.name,
                        "the device's cagents has no multiplexing; using a stream per connection"
                    );
                    unsupported_until = Some(Instant::now() + MULTIPLEX_RETRY);
                    for waiting in waiting {
                        forward_legacy(&mut legacy, waiting.socket);
                    }
                }
                (Ended::Failed, _) if !greeted && !retired => {
                    failures = failures.saturating_add(1);
                    start_after = Some(Instant::now() + session_backoff(failures));
                }
                (Ended::Failed, _) => {}
            }
        }
    }
    transport.cancelled.cancel();
    drop(listener);
    for session in sessions {
        if let Some(mut child) = session.link.child {
            let _ = child.kill();
            let _ = child.wait();
        }
        session.stop_diagnostics.cancel();
        if let Some(worker) = session.diagnostics {
            join_bounded(worker, MASTER_EXIT_TIMEOUT);
        }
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
        .min(Duration::from_secs(5))
}

#[cfg(test)]
mod tests;
