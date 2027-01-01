use super::*;
use crate::device::shared_ssh::{Destination, JOIN_REACH, Plan, Route, scope::Scope};
use crate::device::ssh_carrier::{
    remote_command, spawn_link, spawn_scoped_link, spawn_shared_link, unsupported,
};
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::SystemTime;

fn transport(directory: &Path) -> Arc<Transport> {
    transport_for(directory, Arc::new(SshCarrier))
}

fn transport_for(directory: &Path, carrier: Arc<dyn Carrier>) -> Arc<Transport> {
    Arc::new(Transport {
        carrier,
        device: Device {
            name: "fixture".into(),
            host: "fixture".into(),
            executable: "cagents".into(),
        },
        no_start: false,
        directory: directory.to_path_buf(),
        pool: Arc::new(Mutex::new(Vec::new())),
        paused: Mutex::new(None),
        accept_error: Mutex::new(None),
        stream: Mutex::new(None),
        cancelled: Cancellation::new().unwrap(),
    })
}

fn file(stream: UnixStream) -> File {
    File::from(OwnedFd::from(stream))
}

/// A daemon that echoes each connection until its writer half-closes.
fn echo_daemon() -> Result<UnixStream, Refusal> {
    let (ours, daemon) = UnixStream::pair().map_err(|error| Refusal::Failed(error.to_string()))?;
    thread::spawn(move || {
        let mut reader = &daemon;
        let mut writer = &daemon;
        let _ = io::copy(&mut reader, &mut writer);
        let _ = daemon.shutdown(std::net::Shutdown::Write);
    });
    Ok(ours)
}

struct FixtureLink;

impl LinkLifecycle for FixtureLink {
    fn finish(
        self: Box<Self>,
        transport: &Transport,
        status: &StreamStatus,
        _: Greeting,
    ) -> LinkEnd {
        LinkEnd::Failed(StreamFailure {
            diagnostic: Some(format!(
                "the session with {} ended",
                status.carrier().peer_label(&transport.device)
            )),
            ..StreamFailure::default()
        })
    }
}

/// A device served in-process over socket pairs, as SSH would carry it.
pub(super) fn device(open: Open) -> Link {
    link(move |input, output| {
        let _ = serve(Bridged::new(input, output), open, || false);
    })
}

/// A device's end of a session, given what it reads and writes.
fn link(device: impl FnOnce(File, File) + Send + 'static) -> Link {
    let (window_input, device_input) = UnixStream::pair().unwrap();
    let (device_output, window_output) = UnixStream::pair().unwrap();
    thread::spawn(move || device(file(device_input), file(device_output)));
    Link {
        diagnostics: CarrierDiagnostics::Ssh,
        peer_reached: false,
        input: file(window_input),
        output: file(window_output),
        lifecycle: Box::new(FixtureLink),
    }
}

/// A device of any version: after its greeting, `answer` says what it says to
/// each frame.
pub(super) fn answering(mut answer: impl FnMut(&Frame, &mut Outbound) + Send + 'static) -> Link {
    link(move |mut input, mut output| {
        let mut outbound = Outbound::default();
        outbound.push(Kind::Hello, 0, &hello());
        let mut decoder = Decoder::default();
        let mut buffer = [0; 4096];
        loop {
            outbound.flush(&mut output).unwrap();
            match input.read(&mut buffer) {
                Ok(count) if count > 0 => decoder.extend(&buffer[..count]),
                _ => return,
            }
            while let Some(frame) = decoder.next().unwrap() {
                answer(&frame, &mut outbound);
            }
        }
    })
}

#[derive(Default)]
struct AdmissionLog {
    down_rejections: usize,
    unattended_waiting_since: Option<SystemTime>,
    explicit_waiting_since: Option<SystemTime>,
}

struct FixtureCarrier<F> {
    diagnostics: CarrierDiagnostics,
    sessions: Arc<AtomicUsize>,
    /// Admits sessions as the SSH carrier does, by this destination's record.
    destination: Option<Destination>,
    /// Clock used by `admit`; defaults to wall-clock `SystemTime::now()`.
    clock: Option<Arc<Mutex<SystemTime>>>,
    /// Observations recorded on each `admit` call.
    admissions: Arc<Mutex<AdmissionLog>>,
    /// How each session was let connect.
    routes: Arc<Mutex<Vec<Route>>>,
    /// Connect timeout override given to each session.
    connect_timeouts: Arc<Mutex<Vec<Option<Duration>>>>,
    connect: F,
}

impl<F> Carrier for FixtureCarrier<F>
where
    F: Fn(usize) -> Result<Link, StartFailure> + Send + Sync,
{
    fn diagnostics(&self) -> CarrierDiagnostics {
        self.diagnostics
    }

    fn admit(&self, _: &Device, unattended: bool, waiting_since: Option<SystemTime>) -> Admission {
        let now = self
            .clock
            .as_ref()
            .map_or_else(SystemTime::now, |clock| *clock.lock().unwrap());
        let admission = self
            .destination
            .as_ref()
            .map_or(Admission::Start(Plan::default()), |destination| {
                destination.admission(unattended, waiting_since, true, || true, now)
            });
        let mut log = self.admissions.lock().unwrap();
        match &admission {
            Admission::Down(..) => log.down_rejections += 1,
            Admission::Wait => {
                if let Some(since) = waiting_since {
                    if unattended {
                        log.unattended_waiting_since.get_or_insert(since);
                    } else {
                        log.explicit_waiting_since.get_or_insert(since);
                    }
                }
            }
            Admission::Start(_) => {}
        }
        admission
    }

    fn connect(&self, _: &Device, _: bool, plan: Plan) -> Result<Link, StartFailure> {
        self.routes.lock().unwrap().push(plan.route);
        self.connect_timeouts
            .lock()
            .unwrap()
            .push(plan.connect_timeout);
        (self.connect)(self.sessions.fetch_add(1, Ordering::SeqCst))
    }
}

pub(super) struct Bridge {
    socket: PathBuf,
    pub(super) transport: Arc<Transport>,
    worker: Option<thread::JoinHandle<()>>,
    sessions: Arc<AtomicUsize>,
    admissions: Arc<Mutex<AdmissionLog>>,
    routes: Arc<Mutex<Vec<Route>>>,
    connect_timeouts: Arc<Mutex<Vec<Option<Duration>>>>,
    slept: Arc<AtomicBool>,
    _directory: tempfile::TempDir,
}

impl Bridge {
    /// A window-side bridge whose `n`th session `link` starts.
    pub(super) fn start(link: impl Fn(usize) -> Link + Send + Sync + 'static) -> Self {
        Self::with_connector(CarrierDiagnostics::Ssh, move |n| Ok(link(n)))
    }

    fn with_connector(
        carrier: CarrierDiagnostics,
        connect: impl Fn(usize) -> Result<Link, StartFailure> + Send + Sync + 'static,
    ) -> Self {
        Self::admitted_by(carrier, None, false, connect)
    }

    /// A bridge that admits sessions by `destination`'s shared record.
    fn admitted_by(
        carrier: CarrierDiagnostics,
        destination: Option<Destination>,
        no_start: bool,
        connect: impl Fn(usize) -> Result<Link, StartFailure> + Send + Sync + 'static,
    ) -> Self {
        Self::admitted_by_clock(carrier, destination, None, no_start, connect)
    }

    /// [`Self::admitted_by`] using an optional controlled clock for admission.
    fn admitted_by_clock(
        carrier: CarrierDiagnostics,
        destination: Option<Destination>,
        clock: Option<Arc<Mutex<SystemTime>>>,
        no_start: bool,
        connect: impl Fn(usize) -> Result<Link, StartFailure> + Send + Sync + 'static,
    ) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let sessions = Arc::new(AtomicUsize::new(0));
        let admissions = Arc::new(Mutex::new(AdmissionLog::default()));
        let routes = Arc::new(Mutex::new(Vec::new()));
        let connect_timeouts = Arc::new(Mutex::new(Vec::new()));
        let mut transport = transport_for(
            directory.path(),
            Arc::new(FixtureCarrier {
                diagnostics: carrier,
                sessions: sessions.clone(),
                destination,
                clock,
                admissions: admissions.clone(),
                routes: routes.clone(),
                connect_timeouts: connect_timeouts.clone(),
                connect,
            }),
        );
        Arc::get_mut(&mut transport).unwrap().no_start = no_start;
        let socket = directory.path().join("daemon.sock");
        let listener = crate::descriptor::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let owned = transport.clone();
        let slept = Arc::new(AtomicBool::new(false));
        let asleep = slept.clone();
        let worker = thread::spawn(move || {
            run_noticing(listener, owned, crate::descriptor::accept, move || {
                asleep
                    .swap(false, Ordering::SeqCst)
                    .then_some(Duration::from_secs(3600))
            });
        });
        Self {
            socket,
            transport,
            worker: Some(worker),
            sessions,
            admissions,
            routes,
            connect_timeouts,
            slept,
            _directory: directory,
        }
    }

    /// The computer sleeps for an hour and wakes, and the bridge notices.
    fn sleep(&self) {
        self.slept.store(true, Ordering::SeqCst);
        assert!(eventually(|| !self.slept.load(Ordering::SeqCst)));
    }

    pub(super) fn connect(&self) -> UnixStream {
        let stream = UnixStream::connect(&self.socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        stream
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.transport.cancelled.cancel();
        if let Some(worker) = self.worker.take() {
            worker.join().unwrap();
        }
    }
}

fn settle(mut ending: Ending, transport: &Transport) -> (Ended, Vec<Waiting>) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ending.settled(Instant::now(), false) {
        assert!(Instant::now() < deadline, "carrier did not settle");
        thread::sleep(Duration::from_millis(5));
    }
    ending.finish(transport)
}

fn round_trip(stream: &mut UnixStream, message: &[u8]) {
    stream.write_all(message).unwrap();
    echoed(stream, message);
}

#[track_caller]
fn echoed(stream: &mut UnixStream, message: &[u8]) {
    let mut reply = vec![0; message.len()];
    stream.read_exact(&mut reply).unwrap();
    assert_eq!(reply, message);
}

/// Waits for the other side to end `stream` without another byte. The signal
/// that a child of any test has ended interrupts a read with a deadline: this
/// reads on, where a single `read` fails.
#[track_caller]
pub(super) fn assert_ends(stream: &mut UnixStream) {
    assert_eq!(stream.read_to_end(&mut Vec::new()).unwrap(), 0);
}

#[test]
fn frames_arrive_whole_however_the_pipe_cuts_them() {
    let mut outbound = Outbound::default();
    outbound.push(Kind::Hello, 0, &hello());
    outbound.push(Kind::Data, 7, b"daemon frame");
    outbound.push(Kind::Credit, 7, &42u32.to_be_bytes());
    let bytes = outbound.bytes.iter().copied().collect::<Vec<_>>();
    let mut decoder = Decoder::default();
    let mut frames = Vec::new();
    for byte in bytes {
        decoder.extend(&[byte]);
        while let Some(frame) = decoder.next().unwrap() {
            frames.push(frame);
        }
    }
    assert_eq!(frames.len(), 3);
    check_hello(&frames[0]).unwrap();
    assert_eq!(
        (
            frames[1].kind,
            frames[1].stream,
            frames[1].payload.as_slice()
        ),
        (Kind::Data, 7, &b"daemon frame"[..])
    );
    assert_eq!(frames[2].kind, Kind::Credit);

    let mut oversized = Decoder::default();
    oversized.extend(&[Kind::Data as u8, 0, 0, 0, 1]);
    oversized.extend(&((MAX_PAYLOAD + 1) as u32).to_be_bytes());
    assert!(oversized.next().is_err());
    // A later version may say more than this one knows.
    let mut unknown = Decoder::default();
    unknown.extend(&[200, 0, 0, 0, 0, 0, 0, 0, 2, 1, 2]);
    unknown.extend(&[Kind::Pong as u8, 0, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(unknown.next().unwrap().unwrap().kind, Kind::Pong);
    let mut longer = hello();
    longer.extend(b"and more");
    check_hello(&Frame {
        kind: Kind::Hello,
        stream: 0,
        payload: longer,
    })
    .unwrap();
}

#[test]
fn every_refusal_is_read_as_it_was_sent() {
    for refusal in [
        Refusal::Absent,
        Refusal::Transitioning {
            reservation_only: false,
        },
        Refusal::Transitioning {
            reservation_only: true,
        },
        Refusal::Stale,
        Refusal::Failed("socket gone".into()),
    ] {
        assert_eq!(Refusal::decode(&refusal.encode()), refusal);
    }
    assert!(matches!(Refusal::decode(&[99, 1]), Refusal::Failed(_)));
}

/// A window's cards and chats each hold a daemon connection; all of them
/// share one session with the device, which answers each as its own.
#[test]
fn many_connections_share_one_session() {
    let bridge = Bridge::start(|_| device(Arc::new(echo_daemon)));
    let mut streams = (0..40).map(|_| bridge.connect()).collect::<Vec<_>>();
    for (index, stream) in streams.iter_mut().enumerate() {
        round_trip(stream, format!("request {index}").as_bytes());
    }
    for (index, stream) in streams.iter_mut().enumerate().rev() {
        round_trip(stream, format!("again {index}").as_bytes());
    }
    assert_eq!(bridge.sessions.load(Ordering::SeqCst), 1);
    let status = bridge.transport.newest_stream().unwrap();
    assert!(status.answered.load(Ordering::Acquire));
    assert_eq!(status.reached(), Some(Reached::BridgeStarted));
}

/// A connection's write half closing reaches the daemon, whose reply and
/// end still come back, as the per-connection bridge's stdin EOF did.
#[test]
fn a_half_close_reaches_the_daemon_and_its_end_comes_back() {
    let bridge = Bridge::start(|_| device(Arc::new(echo_daemon)));
    let mut stream = bridge.connect();
    stream.write_all(b"last words").unwrap();
    stream.shutdown(std::net::Shutdown::Write).unwrap();
    let mut reply = Vec::new();
    stream.read_to_end(&mut reply).unwrap();
    assert_eq!(reply, b"last words");
}

/// A connection whose reader stops while its daemon keeps sending fills only
/// its own window; the others keep answering promptly.
#[test]
fn a_stalled_reader_does_not_hold_up_the_others() {
    let bridge = Bridge::start(|_| device(Arc::new(echo_daemon)));
    let mut stalled = bridge.connect();
    let mut other = bridge.connect();
    round_trip(&mut other, b"before");
    // Far more than the stream's window and the sockets' buffers: the echo
    // fills them and then waits on this reader, which never reads.
    let bulk = vec![7u8; 8 * 1024 * 1024];
    let mut writer = stalled.try_clone().unwrap();
    writer
        .set_write_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    let writing = thread::spawn(move || {
        let _ = writer.write_all(&bulk);
    });
    thread::sleep(Duration::from_millis(300));
    let started = Instant::now();
    for index in 0..20 {
        round_trip(&mut other, format!("meanwhile {index}").as_bytes());
    }
    assert!(started.elapsed() < Duration::from_secs(2));
    writing.join().unwrap();
    // The stalled stream still delivers in order once read.
    let mut first = [0u8; 4096];
    stalled.read_exact(&mut first).unwrap();
    assert!(first.iter().all(|&byte| byte == 7));
}

/// A daemon the device can't reach comes back as the receipt the
/// per-connection bridge gave, recorded before the caller sees the end.
#[test]
fn a_refused_stream_is_classified_before_it_ends() {
    let bridge = Bridge::start(|_| device(Arc::new(|| Err(Refusal::Absent))));
    let mut stream = bridge.connect();
    let _ = stream.write_all(b"hello");
    let mut reply = Vec::new();
    assert_eq!(stream.read_to_end(&mut reply).unwrap_or(0), 0);
    let status = bridge.transport.newest_stream().unwrap();
    assert!(status.failure().daemon_missing);
    assert!(!status.answered.load(Ordering::Acquire));
    assert!(!status.awaiting.load(Ordering::Acquire));
}

/// A device of 0.2.19 or older, which can't serve what replaced it, sends new
/// connections to a session running the new one, unseen by the caller.
#[test]
fn a_device_that_says_it_was_replaced_is_reached_by_another_session() {
    let bridge = Bridge::start(|session| {
        if session > 0 {
            return device(Arc::new(echo_daemon));
        }
        answering(|frame, outbound| {
            if frame.kind == Kind::Open {
                let refusal = Refusal::Stale.encode();
                outbound.push(Kind::Refused, frame.stream, &refusal);
                outbound.push(Kind::GoAway, 0, &[]);
            }
        })
    });
    let mut stream = bridge.connect();
    round_trip(&mut stream, b"reaches the new cagents");
    assert_eq!(bridge.sessions.load(Ordering::SeqCst), 2);
}

/// A bridge to the device that `link` makes, and a connection that says
/// `words`, as many as its socket holds before the session starts.
fn spoken(words: &[u8], link: impl Fn() -> Link + Send + Sync + 'static) -> (Bridge, UnixStream) {
    let (said, heard) = mpsc::channel();
    let heard = Mutex::new(heard);
    let bridge = Bridge::start(move |_| {
        heard.lock().unwrap().recv().unwrap();
        link()
    });
    let mut stream = bridge.connect();
    stream.set_nonblocking(true).unwrap();
    let held = stream.write(words).unwrap();
    stream.set_nonblocking(false).unwrap();
    said.send(()).unwrap();
    stream.write_all(&words[held..]).unwrap();
    (bridge, stream)
}

/// What a connection says first is with the device as soon as the request to
/// open it. An older device passes that over and is sent it once it opened the
/// stream, so its daemon is told the same.
#[test]
fn first_words_travel_with_the_request_to_open_the_stream() {
    for takes_them in [true, false] {
        let heard = Arc::new(Mutex::new(Vec::new()));
        let noted = heard.clone();
        let (_bridge, mut stream) = spoken(b"greeting", move || {
            let noted = noted.clone();
            answering(move |frame, outbound| {
                let told = &frame.payload[..];
                match frame.kind {
                    Kind::Open if takes_them => {
                        let taken = (told.len() as u32).to_be_bytes();
                        outbound.push(Kind::Opened, frame.stream, &taken);
                        outbound.push(Kind::Data, frame.stream, told);
                    }
                    Kind::Open => outbound.push(Kind::Opened, frame.stream, &[]),
                    Kind::Data => outbound.push(Kind::Data, frame.stream, told),
                    _ => return,
                }
                noted.lock().unwrap().push((frame.kind, told.to_vec()));
            })
        });
        let mut reply = [0; 8];
        stream.read_exact(&mut reply).unwrap();
        assert_eq!(&reply, b"greeting");
        round_trip(&mut stream, b"request");

        let mut expected = vec![(Kind::Open, b"greeting".to_vec())];
        if !takes_them {
            expected.push((Kind::Data, b"greeting".to_vec()));
        }
        expected.push((Kind::Data, b"request".to_vec()));
        assert_eq!(*heard.lock().unwrap(), expected);
    }
}

/// The device may take only some of what came with the request. The rest
/// follows like everything said later.
#[test]
fn first_words_longer_than_a_frame_arrive_whole() {
    let words = (0..100_000_u64)
        .map(|index| ((index * index) >> 9) as u8)
        .collect::<Vec<_>>();
    let takes_half = || {
        answering(|frame, outbound| match frame.kind {
            Kind::Open => {
                assert!(!frame.payload.is_empty(), "nothing came along");
                let taken = &frame.payload[..frame.payload.len() / 2];
                let count = (taken.len() as u32).to_be_bytes();
                outbound.push(Kind::Opened, frame.stream, &count);
                outbound.push(Kind::Data, frame.stream, taken);
            }
            Kind::Data => outbound.push(Kind::Data, frame.stream, &frame.payload),
            _ => {}
        })
    };
    for (_bridge, mut stream) in [
        spoken(&words, || device(Arc::new(echo_daemon))),
        spoken(&words, takes_half),
    ] {
        let mut reply = vec![0; words.len()];
        stream.read_exact(&mut reply).unwrap();
        assert!(reply == words, "they came back changed");
        round_trip(&mut stream, b"request");
    }
}

/// Nobody has to speak first.
#[test]
fn a_connection_that_says_nothing_is_opened_all_the_same() {
    let bridge = Bridge::start(|_| {
        device(Arc::new(|| {
            let (ours, mut daemon) = UnixStream::pair().unwrap();
            daemon.write_all(b"welcome").unwrap();
            Ok(ours)
        }))
    });
    let mut reply = Vec::new();
    bridge.connect().read_to_end(&mut reply).unwrap();
    assert_eq!(reply, b"welcome");
}

/// All that a device says after its greeting reaches the window packed, and
/// none of it reads differently.
#[test]
fn a_session_is_packed_from_its_start() {
    let said = Arc::new(Mutex::new(Vec::new()));
    let noted = said.clone();
    let bridge = Bridge::start(move |_| {
        let noted = noted.clone();
        link(move |input, mut output| {
            let (told, mut heard) = UnixStream::pair().unwrap();
            thread::spawn(move || {
                let mut buffer = [0; 4096];
                while let Ok(count @ 1..) = heard.read(&mut buffer) {
                    noted.lock().unwrap().extend(&buffer[..count]);
                    if output.write_all(&buffer[..count]).is_err() {
                        return;
                    }
                }
            });
            let session = Bridged::new(input, file(told));
            let _ = serve(session, Arc::new(echo_daemon), || false);
        })
    });
    let message = (0..100_000_u64)
        .map(|index| ((index * index) >> 9) as u8)
        .collect::<Vec<_>>();
    let mut stream = bridge.connect();
    for _ in 0..3 {
        round_trip(&mut stream, &message);
    }

    let mut decoder = Decoder::default();
    decoder.extend(&said.lock().unwrap());
    let mut kinds = std::iter::from_fn(|| decoder.next().unwrap()).map(|frame| frame.kind);
    assert_eq!(kinds.next(), Some(Kind::Hello));
    assert_eq!(kinds.next(), Some(Kind::Packed));
    assert!(kinds.all(|kind| kind == Kind::Packed));
}

/// What an update does to a device: the daemon behind the session is another
/// one, and the session with the window stays.
#[test]
fn a_replaced_daemon_is_reached_over_the_same_session() {
    let daemon = Arc::new(Mutex::new(Vec::<UnixStream>::new()));
    let hosted = daemon.clone();
    let bridge = Bridge::start(move |_| {
        let hosted = hosted.clone();
        device(Arc::new(move || {
            let ours = echo_daemon()?;
            hosted
                .lock()
                .unwrap()
                .push(ours.try_clone().expect("a descriptor to end it by"));
            Ok(ours)
        }))
    });
    for turn in 0..3 {
        let mut streams = [bridge.connect(), bridge.connect()];
        for stream in &mut streams {
            round_trip(stream, format!("daemon {turn}").as_bytes());
        }
        for connection in daemon.lock().unwrap().drain(..) {
            connection.shutdown(std::net::Shutdown::Both).unwrap();
        }
        for stream in &mut streams {
            assert_ends(stream);
        }
    }
    assert_eq!(bridge.sessions.load(Ordering::SeqCst), 1);
}

/// A session that ends takes its connections with it, as a lost SSH
/// connection did, and the next connection starts another.
#[test]
fn a_lost_session_ends_its_connections_and_the_next_starts_another() {
    let ended = Arc::new(Mutex::new(Vec::<UnixStream>::new()));
    let kept = ended.clone();
    let bridge = Bridge::start(move |_| {
        let link = device(Arc::new(echo_daemon));
        // Kept so the test can end the session as SSH dropping would.
        kept.lock().unwrap().push(UnixStream::from(OwnedFd::from(
            link.output.try_clone().unwrap(),
        )));
        link
    });
    let mut first = bridge.connect();
    round_trip(&mut first, b"before");
    for output in ended.lock().unwrap().drain(..) {
        output.shutdown(std::net::Shutdown::Both).unwrap();
    }
    let mut rest = Vec::new();
    assert_eq!(first.read_to_end(&mut rest).unwrap_or(0), 0);
    let mut second = bridge.connect();
    round_trip(&mut second, b"after");
    assert_eq!(bridge.sessions.load(Ordering::SeqCst), 2);
}

#[test]
fn only_an_unknown_flag_means_the_device_has_no_multiplexing() {
    let detail = |text: &str| ForwardingDiagnostics {
        text: text.into(),
        ..ForwardingDiagnostics::default()
    };
    let code = |code: i32| {
        use std::os::unix::process::ExitStatusExt;
        Some(std::process::ExitStatus::from_raw(code << 8))
    };
    let old_multiplex = detail("error: unexpected argument '--multiplex' found");
    let old_no_start = detail("error: unexpected argument '--no-start' found");
    let shipped = detail("cagents: error: unexpected argument '--multiplex' found");
    assert!(unsupported(code(2), &old_multiplex, false));
    assert!(unsupported(code(2), &shipped, false));
    assert!(unsupported(code(2), &old_no_start, false));
    assert!(!unsupported(code(2), &old_multiplex, true));
    assert!(!unsupported(code(255), &old_multiplex, false));
    assert!(!unsupported(
        code(2),
        &detail("error: something else"),
        false
    ));
}

#[test]
fn a_bridge_that_has_not_started_can_still_report_an_ssh_login() {
    let directory = tempfile::tempdir().unwrap();
    for (file, executable, no_start) in [
        (DEFAULT_EXECUTABLE, DEFAULT_EXECUTABLE, false),
        ("custom bridge's cagents", "~/custom bridge's cagents", true),
        ("-custom", "-custom", true),
    ] {
        let path = directory.path().join(file);
        // Record the exact invocation, then wait on stdin without sending Hello.
        crate::test_fixture::write_script(
            &path,
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >&2\nexec /bin/cat >/dev/null\n",
        )
        .unwrap();
        let mut transport = transport(directory.path());
        let config = Arc::get_mut(&mut transport).unwrap();
        config.device.executable = executable.into();
        config.no_start = no_start;
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", &remote_command(&transport.device, transport.no_start)])
            .env("HOME", &transport.directory)
            .env("PATH", &transport.directory);
        let mut session = Session::with_link(spawn_link(command).unwrap()).unwrap();
        let (socket, _client) = UnixStream::pair().unwrap();
        let status = Arc::new(StreamStatus::new(None, false, CarrierDiagnostics::Ssh));
        session.open(1, Waiting::new(socket, status.clone()), Instant::now());
        let deadline = Instant::now() + Duration::from_secs(5);
        while status.reached().is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        let before_hello = silence(&status, &status.failure());
        settle(session.end(), &transport);

        assert_eq!(
            before_hello,
            Some(Silence::Slow(Reached::PeerReached)),
            "{executable}"
        );
        let arguments = if no_start {
            "--no-start daemon bridge --multiplex"
        } else {
            "daemon bridge --multiplex"
        };
        assert_eq!(
            status.failure().diagnostic.as_deref(),
            Some(format!("SSH to fixture exited exit status: 0: {arguments}").as_str())
        );
    }
}

#[test]
fn ssh_that_exits_before_login_is_unreachable() {
    let directory = tempfile::tempdir().unwrap();
    let transport = transport(directory.path());
    let mut command = Command::new("/bin/sh");
    command.args([
        "-c",
        "printf 'ssh: connect to host fixture port 22: Connection refused\n' >&2; exit 255",
    ]);
    let mut session = Session::with_link(spawn_link(command).unwrap()).unwrap();
    let (socket, _client) = UnixStream::pair().unwrap();
    let status = Arc::new(StreamStatus::new(None, false, CarrierDiagnostics::Ssh));
    session.open(1, Waiting::new(socket, status.clone()), Instant::now());
    settle(session.end(), &transport);
    assert_eq!(status.reached(), None);
    assert!(
        matches!(silence(&status, &status.failure()), Some(Silence::Unreachable(reason)) if reason.to_string().contains("Connection refused"))
    );
}

/// A dial that finds the device unreachable over the network tells every
/// process: the record is written before the dial lock is let go, and a
/// greeted session clears it. A login refused here says nothing of others.
#[test]
fn a_dial_that_finds_the_device_down_records_it_and_a_greeting_clears_it() {
    let runtime = tempfile::tempdir().unwrap();
    let directory = tempfile::tempdir().unwrap();
    let transport = transport(directory.path());
    let destination = || Destination::in_directory(runtime.path(), "fixture").unwrap();
    let dial = |said: &str| {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", &format!("printf '{said}\\n' >&2; exit 255")]);
        let plan = Plan {
            destination: Some(destination()),
            route: Route::Alone,
            dial: Some(destination().begin_dial().unwrap()),
            connect_timeout: None,
        };
        let mut session = Session::with_link(spawn_shared_link(command, plan).unwrap()).unwrap();
        assert!(
            destination().begin_dial().is_err(),
            "the dial holds the lock"
        );
        let (socket, _client) = UnixStream::pair().unwrap();
        let status = Arc::new(StreamStatus::new(None, false, CarrierDiagnostics::Ssh));
        session.open(1, Waiting::new(socket, status.clone()), Instant::now());
        settle(session.end(), &transport);
        assert!(destination().begin_dial().is_ok(), "the dial let go");
    };

    dial("fixture@fixture: Permission denied (publickey).");
    assert_eq!(destination().down_reason(SystemTime::now()), None);

    dial("ssh: connect to host fixture port 22: Connection timed out");
    let reason = "connect to host fixture port 22: Connection timed out";
    assert_eq!(
        destination().down_reason(SystemTime::now()).as_deref(),
        Some(reason)
    );
    let now = SystemTime::now();
    assert!(matches!(
        destination().admission(true, None, true, || true, now),
        Admission::Down(UnreachableReason::Reported(recorded), retry_after)
            if recorded == reason && retry_after > now
    ));

    // A session the device greets, here or in another process.
    let plan = Plan {
        destination: Some(destination()),
        route: Route::Alone,
        dial: Some(destination().begin_dial().unwrap()),
        connect_timeout: None,
    };
    let mut link = spawn_shared_link(Command::new("/bin/cat"), plan).unwrap();
    link.lifecycle.greeted();
    assert_eq!(destination().down_reason(SystemTime::now()), None);
    assert!(
        destination().begin_dial().is_ok(),
        "the greeting lets go of the dial"
    );
}

/// A session through a listening shared master has a little while to reach
/// the device, and one that stops answering retires that master's
/// generation; a session on its own does neither.
#[test]
fn a_session_through_a_shared_master_retires_it_when_it_stops_answering() {
    let runtime = tempfile::tempdir().unwrap();
    let destination = || Destination::in_directory(runtime.path(), "fixture").unwrap();
    let master = destination().master().unwrap();
    let link = |route| {
        spawn_shared_link(
            Command::new("/bin/cat"),
            Plan {
                destination: Some(destination()),
                route,
                dial: None,
                connect_timeout: None,
            },
        )
        .unwrap()
    };
    let mut alone = link(Route::Alone);
    assert_eq!(alone.lifecycle.reach_within(), None);
    alone.lifecycle.unanswered();
    assert_eq!(destination().master(), Some(master.clone()));

    let mut joined = link(Route::Join(master.clone()));
    assert_eq!(joined.lifecycle.reach_within(), Some(JOIN_REACH));
    joined.lifecycle.unanswered();
    assert_eq!(destination().master().unwrap().generation, 1);
    // Its replacement leads a master of the next generation.
    assert!(matches!(
        destination().admission(false, None, true, || true, SystemTime::now()),
        Admission::Start(Plan { route: Route::Lead(next), .. }) if next.generation == 1
    ));
}

/// Waits up to five seconds for `condition`.
fn eventually(condition: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !condition() {
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(10));
    }
    true
}

/// A shell that writes `said` to stderr as SSH would, then keeps the session
/// open.
fn saying(said: &str) -> Command {
    let mut command = Command::new("/bin/sh");
    command.args(["-c", "printf '%s\\n' \"$1\" >&2; exec sleep 30", "sh", said]);
    command
}

/// The dial lets go once the device's login receipt arrives, not at the
/// greeting, so others join the master it started, or connect, without
/// waiting for the device's cagents; the down record goes first.
#[test]
fn a_dial_lets_go_once_the_device_is_reached() {
    let runtime = tempfile::tempdir().unwrap();
    let destination = || Destination::in_directory(runtime.path(), "fixture").unwrap();
    let now = SystemTime::now();
    destination()
        .record_down(
            "connect to host fixture port 22: Connection timed out",
            now - Duration::from_secs(15),
            now,
        )
        .unwrap();
    let plan = Plan {
        destination: Some(destination()),
        route: Route::Alone,
        dial: Some(destination().begin_dial().unwrap()),
        connect_timeout: None,
    };
    let session = Session::with_link(
        spawn_shared_link(saying(&format!("\n{BRIDGE_LOGIN_MARKER}")), plan).unwrap(),
    )
    .unwrap();
    assert!(eventually(|| destination().begin_dial().is_ok()));
    assert_eq!(destination().down_reason(SystemTime::now()), None);
    assert!(session.greeting == Greeting::Pending);
}

/// A master that refuses another session, as at sshd's `MaxSessions`, is
/// busy rather than dead: SSH connects on its own instead, and the session
/// neither has the joining session's time limit nor retires the master.
#[test]
fn a_session_the_shared_master_refuses_connects_on_its_own() {
    let runtime = tempfile::tempdir().unwrap();
    let destination = || Destination::in_directory(runtime.path(), "fixture").unwrap();
    let master = destination().master().unwrap();
    let plan = Plan {
        destination: Some(destination()),
        route: Route::Join(master.clone()),
        dial: None,
        connect_timeout: None,
    };
    let mut session = Session::with_link(
        spawn_shared_link(
            saying(
                "mux_client_request_session: session request failed: Session open refused by peer",
            ),
            plan,
        )
        .unwrap(),
    )
    .unwrap();
    assert!(eventually(|| session
        .link
        .lifecycle
        .reach_within()
        .is_none()));
    assert_eq!(session.reach_by(), None);
    session.link.lifecycle.unanswered();
    assert_eq!(destination().master(), Some(master));
}

/// Ends a dial that led through `scope` as one whose scope could not be had
/// ends: before the login receipt, with an exit of neither SSH's own nor a
/// signal. A failure on the device before its receipt ends one the same way.
fn end_a_lead_without_reaching_the_device(scope: &'static Scope) {
    let runtime = tempfile::tempdir().unwrap();
    let directory = tempfile::tempdir().unwrap();
    let transport = transport(directory.path());
    let destination = Destination::in_directory(runtime.path(), "fixture").unwrap();
    let mut command = Command::new("/bin/sh");
    command.args([
        "-c",
        "printf 'Failed to start transient scope unit: Access denied\\n' >&2; exit 1",
    ]);
    let plan = Plan {
        route: Route::Lead(destination.master().unwrap()),
        destination: Some(destination),
        dial: None,
        connect_timeout: None,
    };
    let session = Session::with_link(spawn_scoped_link(command, plan, scope).unwrap()).unwrap();
    assert!(matches!(settle(session.end(), &transport).0, Ended::Failed));
}

/// A leading dial whose scope fails, though the trial passed when the
/// process started, stops this process leading once the trial fails too:
/// its sessions join or connect on their own instead.
#[test]
fn a_dial_whose_scope_fails_stops_this_process_leading() {
    static WORKS: AtomicBool = AtomicBool::new(true);
    fn trial(_: bool) -> Result<(), String> {
        if WORKS.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err("Failed to connect to user scope bus".into())
        }
    }
    static SCOPE: Scope = Scope::new(trial);
    assert!(SCOPE.available());
    WORKS.store(false, Ordering::SeqCst);
    end_a_lead_without_reaching_the_device(&SCOPE);
    if cfg!(target_os = "linux") {
        assert!(eventually(|| !SCOPE.available()));
    }
}

/// A leading dial that failed on the device as a scope that could not be had
/// would fail is only a failed dial when the trial still passes: the process
/// goes on leading.
#[test]
fn a_dial_that_fails_on_the_device_keeps_this_process_leading() {
    static TRIALS: AtomicUsize = AtomicUsize::new(0);
    fn trial(_: bool) -> Result<(), String> {
        TRIALS.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    static SCOPE: Scope = Scope::new(trial);
    assert!(SCOPE.available());
    end_a_lead_without_reaching_the_device(&SCOPE);
    if cfg!(target_os = "linux") {
        assert!(eventually(
            || TRIALS.load(Ordering::SeqCst) == 2 && SCOPE.settled()
        ));
        assert!(SCOPE.available());
        assert_eq!(TRIALS.load(Ordering::SeqCst), 2, "the first trial stands");
    }
}

/// A systemd older than 254 refuses `--expand-environment=no` as an option
/// it does not know: the trial runs again without it, and masters start in
/// the form that passed. Any other failure is no reason to try again.
#[test]
fn a_systemd_without_the_expansion_option_still_leads() {
    static FORMS: Mutex<Vec<bool>> = Mutex::new(Vec::new());
    fn older(unexpanded: bool) -> Result<(), String> {
        FORMS.lock().unwrap().push(unexpanded);
        if unexpanded {
            Err("exit status: 1: systemd-run: unrecognized option '--expand-environment=no'".into())
        } else {
            Ok(())
        }
    }
    static OLDER: Scope = Scope::new(older);
    static UNREACHABLE: AtomicUsize = AtomicUsize::new(0);
    fn unreachable(_: bool) -> Result<(), String> {
        UNREACHABLE.fetch_add(1, Ordering::SeqCst);
        Err("Failed to connect to user scope bus via local transport".into())
    }
    static NO_MANAGER: Scope = Scope::new(unreachable);
    let unexpanded = |scope: &Scope| {
        scope
            .ssh()
            .get_args()
            .any(|argument| argument == "--expand-environment=no")
    };
    assert!(OLDER.available());
    if cfg!(target_os = "linux") {
        assert_eq!(*FORMS.lock().unwrap(), [true, false]);
        assert!(!unexpanded(&OLDER), "a master starts as the trial passed");
        assert!(!NO_MANAGER.available());
        assert_eq!(UNREACHABLE.load(Ordering::SeqCst), 1);
    }
}

/// A device that fails every login before its receipt, as with a `nologin`
/// shell, has the trial run again at most once a minute after it passes,
/// not at each failed dial.
#[test]
fn a_passing_trial_is_not_run_again_at_each_failed_dial() {
    static TRIALS: AtomicUsize = AtomicUsize::new(0);
    fn trial(_: bool) -> Result<(), String> {
        TRIALS.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    static SCOPE: Scope = Scope::new(trial);
    assert!(SCOPE.available());
    for _ in 0..3 {
        end_a_lead_without_reaching_the_device(&SCOPE);
        assert!(eventually(|| SCOPE.settled()));
    }
    if cfg!(target_os = "linux") {
        assert_eq!(
            TRIALS.load(Ordering::SeqCst),
            2,
            "one start-up trial, one rerun"
        );
        assert!(SCOPE.available());
    }
}

/// A session that does not reach the device in the time its link allows is
/// given up once, and its waiting connection opens on another session.
#[test]
fn a_session_that_does_not_reach_the_device_in_time_is_given_up() {
    struct Joined(Arc<AtomicUsize>);

    impl LinkLifecycle for Joined {
        fn reach_within(&self) -> Option<Duration> {
            Some(Duration::from_millis(300))
        }

        fn unanswered(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }

        fn finish(self: Box<Self>, _: &Transport, _: &StreamStatus, _: Greeting) -> LinkEnd {
            LinkEnd::Failed(StreamFailure::default())
        }
    }

    let unanswered = Arc::new(AtomicUsize::new(0));
    // The device ends of a master that accepts the session and never
    // reaches the device.
    let wedged = Arc::new(Mutex::new(Vec::new()));
    let bridge = Bridge::start({
        let unanswered = unanswered.clone();
        let wedged = wedged.clone();
        move |session| {
            if session > 0 {
                return device(Arc::new(echo_daemon));
            }
            let (input, device_input) = UnixStream::pair().unwrap();
            let (device_output, output) = UnixStream::pair().unwrap();
            wedged.lock().unwrap().extend([device_input, device_output]);
            Link {
                diagnostics: CarrierDiagnostics::Ssh,
                peer_reached: false,
                input: file(input),
                output: file(output),
                lifecycle: Box::new(Joined(unanswered.clone())),
            }
        }
    });
    let started = Instant::now();
    round_trip(&mut bridge.connect(), b"through another session");
    assert!(started.elapsed() >= Duration::from_millis(300));
    assert_eq!(bridge.sessions.load(Ordering::SeqCst), 2);
    assert_eq!(unanswered.load(Ordering::SeqCst), 1, "given up once");
    let timeouts = bridge.connect_timeouts.lock().unwrap().clone();
    assert_eq!(timeouts.len(), 2);
    assert_eq!(
        timeouts[0], None,
        "normal attempt gets full CONNECT_TIMEOUT"
    );
    let fallback = timeouts[1].expect("fallback after unreached Join carries remaining budget");
    assert!(
        fallback >= Duration::from_secs(1) && fallback < CONNECT_TIMEOUT,
        "expected reduced connect timeout in 1s..{CONNECT_TIMEOUT:?}, got {fallback:?}"
    );
}

#[test]
fn remaining_connect_timeout_bounds_fallback_after_unreached_join() {
    assert_eq!(remaining_connect_timeout(Duration::ZERO), CONNECT_TIMEOUT);
    assert_eq!(
        remaining_connect_timeout(Duration::from_millis(300)),
        Duration::from_secs(CONNECT_TIMEOUT.as_secs() - 1)
    );
    assert_eq!(
        remaining_connect_timeout(JOIN_REACH),
        Duration::from_secs(CONNECT_TIMEOUT.as_secs() - JOIN_REACH.as_secs())
    );
    assert_eq!(
        remaining_connect_timeout(JOIN_REACH + Duration::from_millis(50)),
        Duration::from_secs(CONNECT_TIMEOUT.as_secs() - JOIN_REACH.as_secs() - 1)
    );
    assert_eq!(
        remaining_connect_timeout(CONNECT_TIMEOUT - Duration::from_millis(500)),
        Duration::from_secs(1)
    );
    assert_eq!(
        remaining_connect_timeout(CONNECT_TIMEOUT + Duration::from_secs(5)),
        Duration::from_secs(1)
    );
}

/// After an unreached Join falls back with a reduced connect timeout and
/// recovers, a later independent session after that link drops gets the full
/// default connect timeout again.
#[test]
fn fallback_connect_timeout_resets_for_later_independent_sessions() {
    struct Joined;

    impl LinkLifecycle for Joined {
        fn reach_within(&self) -> Option<Duration> {
            Some(Duration::from_millis(200))
        }

        fn finish(self: Box<Self>, _: &Transport, _: &StreamStatus, _: Greeting) -> LinkEnd {
            LinkEnd::Failed(StreamFailure::default())
        }
    }

    let wedged = Arc::new(Mutex::new(Vec::new()));
    let ended = Arc::new(Mutex::new(Vec::<UnixStream>::new()));
    let bridge = Bridge::start({
        let wedged = wedged.clone();
        let ended = ended.clone();
        move |session| {
            if session == 0 {
                let (input, device_input) = UnixStream::pair().unwrap();
                let (device_output, output) = UnixStream::pair().unwrap();
                wedged.lock().unwrap().extend([device_input, device_output]);
                return Link {
                    diagnostics: CarrierDiagnostics::Ssh,
                    peer_reached: false,
                    input: file(input),
                    output: file(output),
                    lifecycle: Box::new(Joined),
                };
            }
            let link = device(Arc::new(echo_daemon));
            if session == 1 {
                ended.lock().unwrap().push(UnixStream::from(OwnedFd::from(
                    link.output.try_clone().unwrap(),
                )));
            }
            link
        }
    });

    let mut first = bridge.connect();
    round_trip(&mut first, b"fallback");
    for output in ended.lock().unwrap().drain(..) {
        output.shutdown(std::net::Shutdown::Both).unwrap();
    }
    assert_ends(&mut first);
    round_trip(&mut bridge.connect(), b"fresh");

    let timeouts = bridge.connect_timeouts.lock().unwrap().clone();
    assert_eq!(timeouts.len(), 3);
    assert_eq!(timeouts[0], None);
    assert!(timeouts[1].is_some_and(|timeout| timeout < CONNECT_TIMEOUT));
    assert_eq!(
        timeouts[2], None,
        "budget must reset for a new independent dial"
    );
}

/// The session tells its link when the device greets it, which is when an
/// SSH link clears the down record and lets go of its dial.
#[test]
fn a_session_tells_its_link_when_the_device_greets_it() {
    struct Greeted(Arc<AtomicUsize>);

    impl LinkLifecycle for Greeted {
        fn greeted(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }

        fn finish(self: Box<Self>, _: &Transport, _: &StreamStatus, _: Greeting) -> LinkEnd {
            LinkEnd::Failed(StreamFailure::default())
        }
    }

    let greeted = Arc::new(AtomicUsize::new(0));
    let bridge = Bridge::start({
        let greeted = greeted.clone();
        move |_| Link {
            lifecycle: Box::new(Greeted(greeted.clone())),
            ..device(Arc::new(echo_daemon))
        }
    });
    round_trip(&mut bridge.connect(), b"hello");
    round_trip(&mut bridge.connect(), b"again");
    assert_eq!(greeted.load(Ordering::SeqCst), 1, "once per session");
}

/// While the device is known down, an unattended connection fails at once,
/// unreachable for the recorded reason, without dialling; one that may start
/// the daemon dials regardless.
#[test]
fn a_device_known_down_fails_unattended_connections_without_dialling() {
    let runtime = tempfile::tempdir().unwrap();
    let destination = || Destination::in_directory(runtime.path(), "fixture").unwrap();
    let reason = "connect to host fixture port 22: Connection timed out";
    let now = SystemTime::now();
    destination()
        .record_down(reason, now - Duration::from_secs(15), now)
        .unwrap();

    let unattended =
        Bridge::admitted_by(CarrierDiagnostics::Ssh, Some(destination()), true, |_| {
            Ok(device(Arc::new(echo_daemon)))
        });
    for _ in 0..3 {
        let mut client = unattended.connect();
        assert_ends(&mut client);
        let stream = unattended.transport.newest_stream().unwrap();
        let error = failed_request_error(
            &unattended.transport.device,
            stream.carrier(),
            silence(&stream, &stream.failure()),
            "connection closed",
            stream.failure().diagnostic(stream.carrier()),
        );
        assert_eq!(reachability_kind(&error), Some(Reachability::Unreachable));
        assert!(error.to_string().contains(reason), "{error}");
    }
    assert_eq!(unattended.sessions.load(Ordering::SeqCst), 0, "no dial");

    let explicit = Bridge::admitted_by(CarrierDiagnostics::Ssh, Some(destination()), false, |_| {
        Ok(device(Arc::new(echo_daemon)))
    });
    round_trip(&mut explicit.connect(), b"anyone there");
    assert_eq!(explicit.sessions.load(Ordering::SeqCst), 1);
}

/// A silent session on an explicit (`no_start = false`) bridge with no new
/// connections waiting still honors the shared down backoff rather than
/// dialling on every retry, and replaces the session once the backoff expires.
#[test]
fn an_unattended_replacement_on_an_explicit_bridge_honors_down_backoff() {
    let runtime = tempfile::tempdir().unwrap();
    let destination = || Destination::in_directory(runtime.path(), "fixture").unwrap();
    let base = SystemTime::now();
    let clock = Arc::new(Mutex::new(base));
    let held = Arc::new(AtomicBool::new(false));
    let stalled = held.clone();
    let bridge = Bridge::admitted_by_clock(
        CarrierDiagnostics::Ssh,
        Some(destination()),
        Some(clock.clone()),
        false,
        move |session| {
            let link = device(Arc::new(echo_daemon));
            Ok(if session == 0 {
                stalling(link, stalled.clone())
            } else {
                link
            })
        },
    );
    let mut open = bridge.connect();
    round_trip(&mut open, b"before the stall");
    assert_eq!(bridge.sessions.load(Ordering::SeqCst), 1);

    // Pin the admission clock at `base` so the 15 s down backoff cannot expire
    // on wall-clock time while we verify repeated unattended probes are held
    // back.
    destination()
        .record_down(
            "connect to host fixture port 22: Connection timed out",
            base - Duration::from_secs(15),
            base,
        )
        .unwrap();
    held.store(true, Ordering::SeqCst);
    bridge.sleep();

    assert!(
        eventually(|| bridge.admissions.lock().unwrap().down_rejections >= 2),
        "unattended replacement probes should repeatedly see the active down record"
    );
    assert!(destination().down_reason(*clock.lock().unwrap()).is_some());
    assert_eq!(
        bridge.sessions.load(Ordering::SeqCst),
        1,
        "unattended replacement must not dial while the device is known down"
    );

    // Advance the clock past the 15 s backoff: the silent session is replaced
    // and its open connection ends so its owner can reconnect.
    *clock.lock().unwrap() = base + Duration::from_secs(20);
    assert_ends(&mut open);
    assert_eq!(bridge.sessions.load(Ordering::SeqCst), 2);
    assert_eq!(destination().down_reason(*clock.lock().unwrap()), None);
    held.store(false, Ordering::SeqCst);
}

/// A person's explicit connection that joins an unattended probe already
/// waiting on the dial lock must not inherit the probe's earlier wait start
/// time and be told down by a dial that began before the person asked.
#[test]
fn a_persons_connection_joining_a_waiting_probe_tries_after_an_older_dial() {
    let runtime = tempfile::tempdir().unwrap();
    let destination = || Destination::in_directory(runtime.path(), "fixture").unwrap();
    let held = Arc::new(AtomicBool::new(false));
    let stalled = held.clone();
    let bridge = Bridge::admitted_by(
        CarrierDiagnostics::Ssh,
        Some(destination()),
        false,
        move |session| {
            let link = device(Arc::new(echo_daemon));
            Ok(if session == 0 {
                stalling(link, stalled.clone())
            } else {
                link
            })
        },
    );
    let mut open = bridge.connect();
    round_trip(&mut open, b"before the stall");
    assert_eq!(bridge.sessions.load(Ordering::SeqCst), 1);

    // Another process holds the dial lock while the silent session starts an
    // unattended replacement probe. Wait until the probe has recorded its own
    // wait start time and polled again with it.
    let dial = destination().begin_dial().unwrap();
    held.store(true, Ordering::SeqCst);
    bridge.sleep();
    assert!(
        eventually(|| {
            bridge
                .admissions
                .lock()
                .unwrap()
                .unattended_waiting_since
                .is_some()
        }),
        "unattended probe did not wait on the dial lock"
    );
    let probe_since = bridge
        .admissions
        .lock()
        .unwrap()
        .unattended_waiting_since
        .unwrap();

    // A dial that started strictly after the probe began waiting, but before
    // the person opens a connection. Because `probe_since` was observed on a
    // second poll after `DIAL_POLL` (200 ms), `probe_since + 10 ms` is already
    // strictly in the past.
    let dialled = probe_since + Duration::from_millis(10);
    let mut person = bridge.connect();
    assert!(
        eventually(|| {
            bridge
                .admissions
                .lock()
                .unwrap()
                .explicit_waiting_since
                .is_some()
        }),
        "explicit connection did not wait on the dial lock"
    );
    let person_since = bridge
        .admissions
        .lock()
        .unwrap()
        .explicit_waiting_since
        .unwrap();
    assert!(
        person_since > dialled,
        "explicit connection should start its own wait instead of inheriting the probe's"
    );

    // That older dial now fails and releases the lock. Use a slow-failure
    // timestamp so the down record stays active well past the test; the
    // person's connection must still dial instead of being told down.
    destination()
        .record_down(
            "connect to host fixture port 22: Connection timed out",
            dialled,
            dialled + Duration::from_secs(15),
        )
        .unwrap();
    drop(dial);

    round_trip(&mut person, b"after the older dial");
    assert_eq!(bridge.sessions.load(Ordering::SeqCst), 2);
    assert!(
        destination().down_reason(SystemTime::now()).is_some(),
        "down record was still active while the explicit connection dialled"
    );
    assert_eq!(bridge.admissions.lock().unwrap().down_rejections, 0);
    held.store(false, Ordering::SeqCst);
}

/// A stream rejected by a shared `.down` record carries `down_until` on its
/// `StreamFailure`, and subsequent non-down streams on the same unattended
/// bridge clear it back to `None`.
#[test]
fn admission_down_records_down_until_and_clears_on_subsequent_stream() {
    let runtime = tempfile::tempdir().unwrap();
    let destination = || Destination::in_directory(runtime.path(), "fixture").unwrap();
    let reason = "connect to host fixture port 22: Connection timed out";
    let now = SystemTime::now();
    destination()
        .record_down(reason, now - Duration::from_secs(15), now)
        .unwrap();

    let absent = Arc::new(AtomicBool::new(false));
    let absent_for_device = absent.clone();
    let unattended = Bridge::admitted_by(
        CarrierDiagnostics::Ssh,
        Some(destination()),
        true,
        move |_| {
            let flag = absent_for_device.clone();
            Ok(device(Arc::new(move || {
                if flag.load(Ordering::SeqCst) {
                    Err(Refusal::Absent)
                } else {
                    echo_daemon()
                }
            })))
        },
    );

    let mut blocked = unattended.connect();
    assert_ends(&mut blocked);
    let stream = unattended.transport.newest_stream().unwrap();
    let failure = stream.failure();
    assert!(
        failure.down_until.is_some_and(|until| until > now),
        "expected future down_until, got {:?}",
        failure.down_until
    );
    assert!(!failure.daemon_missing);
    assert_eq!(unattended.sessions.load(Ordering::SeqCst), 0, "no dial");

    // Once the shared `.down` record is cleared, a succeeding stream dials
    // normally and leaves `down_until == None`.
    destination().clear_down(SystemTime::now());
    round_trip(&mut unattended.connect(), b"back online");
    assert_eq!(unattended.sessions.load(Ordering::SeqCst), 1);
    let recovered = unattended.transport.newest_stream().unwrap();
    assert_eq!(recovered.failure().down_until, None);

    // A later non-down refusal also reports `down_until == None`.
    absent.store(true, Ordering::SeqCst);
    let mut refused = unattended.connect();
    assert_ends(&mut refused);
    let absent_stream = unattended.transport.newest_stream().unwrap();
    let absent_failure = absent_stream.failure();
    assert!(absent_failure.daemon_missing);
    assert_eq!(absent_failure.down_until, None);
}

/// A connection made while another process dials the device waits for that
/// dial rather than making its own.
#[test]
fn a_connection_waits_for_another_process_dial() {
    let runtime = tempfile::tempdir().unwrap();
    let destination = || Destination::in_directory(runtime.path(), "fixture").unwrap();
    let dial = destination().begin_dial().unwrap();
    let bridge = Bridge::admitted_by(CarrierDiagnostics::Ssh, Some(destination()), true, |_| {
        Ok(device(Arc::new(echo_daemon)))
    });
    let mut client = bridge.connect();
    client.write_all(b"during the dial").unwrap();
    thread::sleep(Duration::from_millis(500));
    assert_eq!(
        bridge.sessions.load(Ordering::SeqCst),
        0,
        "waits on the dial"
    );
    drop(dial);
    echoed(&mut client, b"during the dial");
    assert_eq!(bridge.sessions.load(Ordering::SeqCst), 1);
    // No master listened, so the window that dialled next leads one.
    assert!(matches!(
        bridge.routes.lock().unwrap()[..],
        [Route::Lead(_)]
    ));
}

/// Even an explicit connection takes the verdict of a dial begun while it
/// waited, rather than make the same 15-second dial again.
#[test]
fn a_connection_that_waited_on_a_failed_dial_fails_with_it() {
    let runtime = tempfile::tempdir().unwrap();
    let destination = || Destination::in_directory(runtime.path(), "fixture").unwrap();
    let dial = destination().begin_dial().unwrap();
    let bridge = Bridge::admitted_by(CarrierDiagnostics::Ssh, Some(destination()), false, |_| {
        Ok(device(Arc::new(echo_daemon)))
    });
    let mut client = bridge.connect();
    thread::sleep(FIRST_WORDS + Duration::from_millis(500));
    let reason = "connect to host fixture port 22: Connection timed out";
    let now = SystemTime::now();
    destination().record_down(reason, now, now).unwrap();
    drop(dial);
    assert_ends(&mut client);
    let stream = bridge.transport.newest_stream().unwrap();
    assert!(
        matches!(silence(&stream, &stream.failure()), Some(Silence::Unreachable(recorded)) if recorded.to_string() == reason)
    );
    assert_eq!(bridge.sessions.load(Ordering::SeqCst), 0, "no second dial");
    // A connection made afresh tries.
    round_trip(&mut bridge.connect(), b"explicit");
    assert_eq!(bridge.sessions.load(Ordering::SeqCst), 1);
}

/// A connection asks for a session only once it has spoken, but its wait began
/// when it was accepted. It takes the verdict of a dial begun in between, too.
#[test]
fn a_connection_yet_to_speak_fails_with_a_dial_begun_since() {
    let runtime = tempfile::tempdir().unwrap();
    let destination = || Destination::in_directory(runtime.path(), "fixture").unwrap();
    // Keeps the connection waiting until the verdict is there.
    let dial = destination().begin_dial().unwrap();
    let bridge = Bridge::admitted_by(CarrierDiagnostics::Ssh, Some(destination()), false, |_| {
        Ok(device(Arc::new(echo_daemon)))
    });
    let mut client = bridge.connect();
    // Often enough to see it accepted before `FIRST_WORDS` are over.
    while bridge.transport.newest_stream().is_none() {
        thread::sleep(Duration::from_millis(1));
    }
    thread::sleep(FIRST_WORDS / 5);
    let now = SystemTime::now();
    destination()
        .record_down(
            "connect to host fixture port 22: Connection timed out",
            now,
            now,
        )
        .unwrap();
    drop(dial);
    assert_ends(&mut client);
    assert_eq!(bridge.sessions.load(Ordering::SeqCst), 0, "no second dial");
}

/// An explicit connection made while an older dial was under way, as just
/// after the network came back, tries for itself when that dial fails.
#[test]
fn an_explicit_connection_tries_after_a_dial_begun_before_it() {
    let runtime = tempfile::tempdir().unwrap();
    let destination = || Destination::in_directory(runtime.path(), "fixture").unwrap();
    let dial = destination().begin_dial().unwrap();
    let dialled = SystemTime::now();
    thread::sleep(Duration::from_millis(20));
    let bridge = Bridge::admitted_by(CarrierDiagnostics::Ssh, Some(destination()), false, |_| {
        Ok(device(Arc::new(echo_daemon)))
    });
    let mut client = bridge.connect();
    client.write_all(b"during the older dial").unwrap();
    thread::sleep(Duration::from_millis(500));
    destination()
        .record_down(
            "connect to host fixture port 22: Connection timed out",
            dialled,
            SystemTime::now(),
        )
        .unwrap();
    drop(dial);
    echoed(&mut client, b"during the older dial");
    assert_eq!(bridge.sessions.load(Ordering::SeqCst), 1);
}

#[test]
fn peer_offline_is_recorded_before_the_waiting_connection_ends() {
    let connection = ConnectionDiagnostics {
        path: ConnectionPath::Relayed,
        rtt_ms: Some(80),
    };
    let bridge = Bridge::with_connector(CarrierDiagnostics::Peer(None), move |_| {
        Err(StartFailure {
            carrier: CarrierDiagnostics::Peer(Some(connection)),
            error: io::Error::new(
                io::ErrorKind::HostUnreachable,
                UnreachableReason::PeerOffline,
            ),
        })
    });
    let mut client = bridge.connect();
    assert_ends(&mut client);
    let stream = bridge.transport.newest_stream().unwrap();
    assert_eq!(
        stream.failure().diagnostic(stream.carrier()).as_deref(),
        Some("peer offline (relayed, 80 ms)")
    );
    let error = failed_request_error(
        &bridge.transport.device,
        stream.carrier(),
        silence(&stream, &stream.failure()),
        "connection closed",
        stream.failure().diagnostic(stream.carrier()),
    );
    assert_eq!(reachability_kind(&error), Some(Reachability::Unreachable));
    assert_eq!(unreachable(&error).unwrap().connection, Some(connection));
    assert_eq!(
        error.to_string(),
        "fixture could not be reached: peer offline (relayed, 80 ms). Check that the device is online, then try again."
    );
}

#[test]
fn a_relayed_session_keeps_its_path_and_latency_on_the_stream() {
    let connection = ConnectionDiagnostics {
        path: ConnectionPath::Relayed,
        rtt_ms: Some(80),
    };
    let bridge = Bridge::with_connector(CarrierDiagnostics::Peer(None), move |_| {
        let mut link = device(Arc::new(|| {
            Err(Refusal::Failed("daemon unavailable".into()))
        }));
        link.diagnostics = CarrierDiagnostics::Peer(Some(connection));
        link.peer_reached = true;
        Ok(link)
    });
    let mut client = bridge.connect();
    assert_ends(&mut client);
    let stream = bridge.transport.newest_stream().unwrap();
    assert_eq!(stream.carrier().connection(), Some(connection));
    assert_eq!(
        stream.failure().diagnostic(stream.carrier()).as_deref(),
        Some("fixture could not open a daemon connection: daemon unavailable (relayed, 80 ms)")
    );
    assert!(silence(&stream, &stream.failure()).is_none());
}

#[test]
fn a_device_window_uses_its_carrier_for_both_start_policies_and_teardown() {
    struct WindowCarrier {
        calls: Arc<Mutex<Vec<(String, bool)>>>,
        settled: Arc<AtomicUsize>,
    }

    struct WindowLink(Arc<AtomicUsize>);

    impl Carrier for WindowCarrier {
        fn diagnostics(&self) -> CarrierDiagnostics {
            CarrierDiagnostics::Peer(None)
        }

        fn connect(&self, device: &Device, no_start: bool, _: Plan) -> Result<Link, StartFailure> {
            self.calls
                .lock()
                .unwrap()
                .push((device.name.clone(), no_start));
            let (window, peer) = UnixStream::pair().unwrap();
            let input = file(window.try_clone().unwrap());
            let peer_input = file(peer.try_clone().unwrap());
            thread::spawn(move || {
                let session = Bridged::new(peer_input, file(peer));
                let _ = serve(session, Arc::new(echo_daemon), || false);
            });
            Ok(Link {
                diagnostics: CarrierDiagnostics::Peer(Some(ConnectionDiagnostics {
                    path: ConnectionPath::Direct,
                    rtt_ms: Some(12),
                })),
                peer_reached: true,
                input,
                output: file(window),
                lifecycle: Box::new(WindowLink(self.settled.clone())),
            })
        }
    }

    impl LinkLifecycle for WindowLink {
        fn poll_end(&mut self, force: bool) -> bool {
            assert!(force, "the window cancelled an open session");
            self.0.fetch_add(1, Ordering::Relaxed);
            true
        }

        fn finish(self: Box<Self>, _: &Transport, _: &StreamStatus, _: Greeting) -> LinkEnd {
            LinkEnd::Failed(StreamFailure::default())
        }
    }

    // Keep socket paths short and separate from the caller's normal runtime.
    let runtime = tempfile::Builder::new()
        .prefix("dc-")
        .tempdir_in("/var/tmp")
        .unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let settled = Arc::new(AtomicUsize::new(0));
    let mut context = ConnectionContext::new(Device {
        name: "fake-device".into(),
        host: "unused.invalid".into(),
        executable: "unused".into(),
    });
    context.no_start = false;
    context.carrier = Arc::new(WindowCarrier {
        calls: calls.clone(),
        settled: settled.clone(),
    });
    let mut open = Vec::new();
    for no_start in [false, true] {
        let path = context
            .socket_path_in(no_start, || Ok(runtime.path().to_owned()))
            .unwrap();
        assert_eq!(
            context
                .socket_path_in(no_start, || panic!("cached bridge should be reused"))
                .unwrap(),
            path
        );
        for bytes in [b"one", b"two"] {
            let mut stream = UnixStream::connect(&path).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            round_trip(&mut stream, bytes);
            open.push(stream);
        }
        let bridges = context.bridges.lock().unwrap();
        let status = bridges[usize::from(no_start)]
            .as_ref()
            .unwrap()
            .transport
            .newest_stream()
            .unwrap();
        assert_eq!(status.reached(), Some(Reached::BridgeStarted));
        assert_eq!(
            status.carrier().connection(),
            Some(ConnectionDiagnostics {
                path: ConnectionPath::Direct,
                rtt_ms: Some(12)
            })
        );
    }
    assert_eq!(
        *calls.lock().unwrap(),
        [("fake-device".into(), false), ("fake-device".into(), true)]
    );
    context.close();
    for mut stream in open {
        assert_ends(&mut stream);
    }
    assert_eq!(settled.load(Ordering::Relaxed), 2);
}

/// Connections opened at once on a cold session wait for it together, and
/// none is lost while the device starts.
#[test]
fn connections_made_before_the_device_answers_wait_for_it() {
    let opened = Arc::new(AtomicUsize::new(0));
    let counted = opened.clone();
    let bridge = Bridge::start(move |_| {
        let counted = counted.clone();
        device(Arc::new(move || {
            // As a daemon starting would.
            thread::sleep(Duration::from_millis(200));
            counted.fetch_add(1, Ordering::SeqCst);
            echo_daemon()
        }))
    });
    let started = Instant::now();
    let mut streams = (0..10).map(|_| bridge.connect()).collect::<Vec<_>>();
    for stream in &mut streams {
        round_trip(stream, b"queued");
    }
    // Opened side by side rather than one after another.
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(opened.load(Ordering::SeqCst), 10);
}

/// The native fixture relay over the same stdin/stdout link as SSH.
fn relayed_device(
    directory: &Path,
    session: usize,
    opened: Arc<AtomicUsize>,
) -> (Link, thread::JoinHandle<()>) {
    let socket = directory.join(format!("peer-{session}.sock"));
    let listener = UnixListener::bind(&socket).unwrap();
    let relay = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/lib/fixture-link.py");
    let mut command = Command::new("/usr/bin/python3");
    command
        .args([
            "-I",
            "-B",
            "-c",
            r#"
from pathlib import Path
import runpy, socket, sys

relay = runpy.run_path(sys.argv[1])["DeviceLink"](Path(sys.argv[2]), "fixture")
with socket.socket(socket.AF_UNIX) as peer:
    peer.connect(sys.argv[3])
    with peer.dup() as replies:
        relay.relay(peer.fileno(), replies.fileno(), lambda: peer.shutdown(socket.SHUT_WR))
"#,
        ])
        .arg(relay)
        .arg(directory)
        .arg(socket);
    let link = spawn_link(command).unwrap();
    let worker = thread::spawn(move || {
        let mut ready = [pollfd(listener.as_raw_fd(), libc::POLLIN)];
        poll(&mut ready, Some(Duration::from_secs(5))).unwrap();
        assert_ne!(ready[0].revents, 0, "fixture relay did not dial its peer");
        let (peer, _) = listener.accept().unwrap();
        let input = file(peer.try_clone().unwrap());
        let open = Arc::new(move || {
            opened.fetch_add(1, Ordering::SeqCst);
            echo_daemon()
        });
        let _ = serve(Bridged::new(input, file(peer)), open, || false);
    });
    (link, worker)
}

#[test]
fn keepalive_timeout_retries_a_pending_connection_when_the_link_loses_replies() {
    let directory = Arc::new(tempfile::tempdir().unwrap());
    let marker = directory.path().join("blackhole-next-after-bytes");
    // Keep Hello so the mux starts keepalives. Lose the Opened and Pong
    // that the real peer would send, with its SSH stdout still open.
    fs::write(&marker, (HEADER + hello().len()).to_string()).unwrap();
    let opened = Arc::new(AtomicUsize::new(0));
    let workers = Arc::new(Mutex::new(Vec::new()));
    let bridge = Bridge::start({
        let directory = directory.clone();
        let opened = opened.clone();
        let workers = workers.clone();
        move |session| {
            let (link, worker) = relayed_device(directory.path(), session, opened.clone());
            workers.lock().unwrap().push(worker);
            link
        }
    });

    let started = Instant::now();
    let mut stream = bridge.connect();
    round_trip(&mut stream, b"answered on the replacement link");
    assert!(started.elapsed() >= PING_DEADLINE);
    assert_eq!(bridge.sessions.load(Ordering::SeqCst), 2);
    assert_eq!(opened.load(Ordering::SeqCst), 2);
    assert!(!marker.exists());
    drop(stream);
    drop(bridge);
    for worker in workers.lock().unwrap().drain(..) {
        worker.join().unwrap();
    }
}

/// Between the device and this computer, a link whose answers can be held
/// back, as over a connection that stalls and then recovers.
fn stalling(link: Link, held: Arc<std::sync::atomic::AtomicBool>) -> Link {
    let (relayed, window_output) = UnixStream::pair().unwrap();
    let mut output = link.output;
    thread::spawn(move || {
        let mut relayed = relayed;
        let mut buffer = [0u8; 4096];
        loop {
            let count = match output.read(&mut buffer) {
                Ok(0) | Err(_) => return,
                Ok(count) => count,
            };
            while held.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(10));
            }
            if relayed.write_all(&buffer[..count]).is_err() {
                return;
            }
        }
    });
    Link {
        output: file(window_output),
        ..link
    }
}

/// A session that stalled long enough for its waiting connection to open
/// elsewhere keeps the connections it carried once it answers again.
#[test]
fn a_session_that_recovers_keeps_its_connections() {
    let held = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stalled = held.clone();
    let bridge = Bridge::start(move |session| {
        let link = device(Arc::new(echo_daemon));
        if session == 0 {
            stalling(link, stalled.clone())
        } else {
            link
        }
    });
    let mut first = bridge.connect();
    round_trip(&mut first, b"before the stall");
    held.store(true, Ordering::SeqCst);
    let mut second = bridge.connect();
    round_trip(&mut second, b"opened on another session");
    assert_eq!(bridge.sessions.load(Ordering::SeqCst), 2);
    held.store(false, Ordering::SeqCst);
    // The device's late answer for the moved connection is set aside.
    thread::sleep(Duration::from_millis(200));
    round_trip(&mut first, b"after the stall");
}

/// The link died without a word, and nothing else asks for the device: the
/// open connections still end soon, so their owners connect again.
#[test]
fn a_silent_session_ends_its_connections_once_another_reaches_the_device() {
    let held = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stalled = held.clone();
    let bridge = Bridge::start(move |session| {
        let link = device(Arc::new(echo_daemon));
        if session == 0 {
            stalling(link, stalled.clone())
        } else {
            link
        }
    });
    let mut open = bridge.connect();
    round_trip(&mut open, b"before the link died");
    held.store(true, Ordering::SeqCst);
    assert_ends(&mut open);
    assert_eq!(bridge.sessions.load(Ordering::SeqCst), 2);
    let mut again = bridge.connect();
    round_trip(&mut again, b"after connecting again");
    assert_eq!(bridge.sessions.load(Ordering::SeqCst), 2);
    held.store(false, Ordering::SeqCst);
}

/// An older session carries on after a stall while the newer one goes
/// unused, and then the whole network pauses. That the device once answered on
/// the newer one doesn't show that it does now, so nothing is given up.
#[test]
fn a_pause_of_the_whole_network_ends_no_connection() {
    let first_held = Arc::new(AtomicBool::new(false));
    let all_held = Arc::new(AtomicBool::new(false));
    let bridge = Bridge::start({
        let (first_held, all_held) = (first_held.clone(), all_held.clone());
        move |session| {
            let link = stalling(device(Arc::new(echo_daemon)), all_held.clone());
            if session == 0 {
                stalling(link, first_held.clone())
            } else {
                link
            }
        }
    });
    let mut open = bridge.connect();
    round_trip(&mut open, b"before the stall");
    first_held.store(true, Ordering::SeqCst);
    let mut passing = bridge.connect();
    round_trip(&mut passing, b"opened on another session");
    first_held.store(false, Ordering::SeqCst);
    drop(passing);
    round_trip(&mut open, b"after the stall");

    all_held.store(true, Ordering::SeqCst);
    thread::sleep(PING_INTERVAL + PING_DEADLINE + REPLACED_GRACE * 2);
    all_held.store(false, Ordering::SeqCst);
    round_trip(&mut open, b"after the pause");
}

/// The device can't be reached when its session falls silent, only a little
/// later: it is tried again without anything new asking for it.
#[test]
fn a_silent_session_is_replaced_once_the_device_can_be_reached_again() {
    let held = Arc::new(AtomicBool::new(false));
    let stalled = held.clone();
    let bridge = Bridge::with_connector(CarrierDiagnostics::Ssh, move |session| match session {
        0 => Ok(stalling(device(Arc::new(echo_daemon)), stalled.clone())),
        1 => Err(StartFailure {
            carrier: CarrierDiagnostics::Ssh,
            error: io::Error::other("no route yet"),
        }),
        _ => Ok(device(Arc::new(echo_daemon))),
    });
    let mut open = bridge.connect();
    round_trip(&mut open, b"before the link died");
    held.store(true, Ordering::SeqCst);
    assert_ends(&mut open);
    assert_eq!(bridge.sessions.load(Ordering::SeqCst), 3);
    held.store(false, Ordering::SeqCst);
}

/// A session the device has greeted.
fn greeted(directory: &Path) -> Session {
    let transport = transport(directory);
    let mut session = Session::with_link(device(Arc::new(echo_daemon))).unwrap();
    for _ in 0..500 {
        session.read(&transport.device).unwrap();
        if session.greeting == Greeting::Accepted {
            return session;
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!("the device did not greet the session");
}

/// A wake asks every link once, whatever it asked before, and gives it the
/// short time to answer. A link that says anything at all is only slow, and
/// has the time it always had.
#[test]
fn a_wake_asks_at_once_and_gives_up_sooner_only_on_silence() {
    let directory = tempfile::tempdir().unwrap();
    let mut session = greeted(directory.path());
    let now = Instant::now();
    session.ask(now, 1, PING_DEADLINE);
    assert_eq!(session.answer_by(), Some(now + PING_DEADLINE));
    // Long past that answer's time by the clock that didn't stop.
    session.woke(now, 2);
    assert_eq!(session.ping.map(|ping| ping.token), Some(2));
    assert_eq!(session.answer_by(), Some(now + WAKE_DEADLINE));
    assert!(session.keepalive(now, 3, false).waiting.is_empty());
    assert!(!session.retiring);

    session.heard = now + Duration::from_millis(1);
    assert_eq!(session.answer_by(), Some(now + PING_DEADLINE));
    session.keepalive(now + WAKE_DEADLINE, 4, false);
    assert!(!session.retiring);

    session.heard = now;
    session.keepalive(now + WAKE_DEADLINE, 5, false);
    assert!(session.retiring);
    // Nobody uses it, so no other is dialled for its sake.
    assert!(!session.strands(now + PING_DEADLINE));
    // One already silent for too long isn't given longer by the next wake.
    session.woke(now + WAKE_DEADLINE, 6);
    assert_eq!(session.ping.map(|ping| ping.token), Some(2));
}

/// A connection that is done at both ends isn't kept waiting by a device
/// that fell silent, so no other session is dialled for it.
#[test]
fn a_finished_connection_is_not_stranded_by_a_silent_device() {
    let directory = tempfile::tempdir().unwrap();
    let mut session = greeted(directory.path());
    session.retiring = true;
    let (socket, _owner) = UnixStream::pair().unwrap();
    let mut relay = Relay::new(socket).unwrap();
    relay.read_done = true;
    let status = session.status.clone();
    session.connected.insert(
        1,
        Connected {
            relay,
            status,
            greeted: None,
            daemon: None,
            opening: None,
        },
    );
    let now = Instant::now();
    session.ask(now, 1, PING_DEADLINE);
    assert!(!session.strands(now));
    assert!(session.strands(now + PING_DEADLINE));
    session.connected.get_mut(&1).unwrap().relay.peer_done = true;
    assert!(!session.strands(now + PING_DEADLINE));
}

/// The link died while the computer slept: its connections end, and a new
/// one opens, sooner than the ordinary check would even have given it up.
#[test]
fn a_wake_replaces_a_dead_link_without_waiting_for_the_next_check() {
    let held = Arc::new(AtomicBool::new(false));
    let stalled = held.clone();
    let bridge = Bridge::start(move |session| {
        let link = device(Arc::new(echo_daemon));
        if session == 0 {
            stalling(link, stalled.clone())
        } else {
            link
        }
    });
    let mut open = bridge.connect();
    round_trip(&mut open, b"before the sleep");
    held.store(true, Ordering::SeqCst);
    bridge.sleep();
    let woke = Instant::now();
    let mut asked = bridge.connect();
    round_trip(&mut asked, b"asked on waking");
    assert!(woke.elapsed() < PING_DEADLINE, "{:?}", woke.elapsed());
    assert_ends(&mut open);
    assert_eq!(bridge.sessions.load(Ordering::SeqCst), 2);
    held.store(false, Ordering::SeqCst);
}

/// The device was updated before the sleep, so its session takes no new
/// connections. Those it has are asked after on waking like any other.
#[test]
fn a_wake_asks_a_session_that_takes_no_new_connections() {
    let directory = tempfile::tempdir().unwrap();
    let mut session = greeted(directory.path());
    session.retiring = true;
    let now = Instant::now();
    session.ask(now, 1, PING_DEADLINE);
    // A question under way when the computer slept is asked again.
    session.woke(now, 2);
    assert_eq!(session.ping.map(|ping| ping.token), Some(2));
    session.heard = now;
    assert_eq!(session.silent_at(), Some(now + WAKE_DEADLINE));
}

/// The link outlived the sleep: it is asked once, no other is tried, and
/// what was under way on it goes on.
#[test]
fn a_wake_keeps_a_link_that_answers() {
    let bridge = Bridge::start(|_| device(Arc::new(echo_daemon)));
    let mut open = (0..5).map(|_| bridge.connect()).collect::<Vec<_>>();
    for stream in &mut open {
        round_trip(stream, b"before the sleep");
    }
    bridge.sleep();
    thread::sleep(WAKE_DEADLINE * 2);
    for stream in &mut open {
        round_trip(stream, b"after the sleep");
    }
    assert_eq!(bridge.sessions.load(Ordering::SeqCst), 1);
}

/// The network returns only after the first link was thought dead and
/// another tried: the request under way is answered on the first, once.
#[test]
fn a_link_that_recovers_after_a_wake_loses_and_repeats_nothing() {
    let held = Arc::new(AtomicBool::new(false));
    let stalled = held.clone();
    let bridge = Bridge::start(move |session| {
        let link = device(Arc::new(echo_daemon));
        if session == 0 {
            stalling(link, stalled.clone())
        } else {
            link
        }
    });
    let mut open = bridge.connect();
    round_trip(&mut open, b"before the sleep");
    held.store(true, Ordering::SeqCst);
    bridge.sleep();
    open.write_all(b"under way").unwrap();
    assert!(eventually(|| bridge.sessions.load(Ordering::SeqCst) == 2));
    held.store(false, Ordering::SeqCst);
    let mut reply = [0; 9];
    open.read_exact(&mut reply).unwrap();
    assert_eq!(&reply, b"under way");
    // Nothing follows it, neither an end nor a second answer.
    thread::sleep(REPLACED_GRACE + WAKE_DEADLINE);
    round_trip(&mut open, b"after the sleep");
}

/// The network isn't back at the first attempt: the second follows soon,
/// without anyone asking, and later ones at the ordinary pace.
#[test]
fn a_network_that_returns_after_a_wake_is_tried_again_soon() {
    let held = Arc::new(AtomicBool::new(false));
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let (stalled, tried) = (held.clone(), attempts.clone());
    let bridge = Bridge::with_connector(CarrierDiagnostics::Ssh, move |session| {
        tried.lock().unwrap().push(Instant::now());
        match session {
            0 => Ok(stalling(device(Arc::new(echo_daemon)), stalled.clone())),
            1..=3 => Err(StartFailure {
                carrier: CarrierDiagnostics::Ssh,
                error: io::Error::other("network is unreachable"),
            }),
            _ => Ok(device(Arc::new(echo_daemon))),
        }
    });
    let mut open = bridge.connect();
    round_trip(&mut open, b"before the sleep");
    held.store(true, Ordering::SeqCst);
    bridge.sleep();
    assert_ends(&mut open);
    let attempts = attempts.lock().unwrap();
    assert_eq!(attempts.len(), 5);
    let after = |index: usize| attempts[index].duration_since(attempts[index - 1]);
    // Each wait runs from a little before the attempt is noted here.
    let noted = Duration::from_millis(20);
    assert!(after(2) + noted >= WAKE_RETRY && after(2) < REPLACE_RETRY);
    assert!(after(3) + noted >= REPLACE_RETRY && after(4) + noted >= REPLACE_RETRY);
    held.store(false, Ordering::SeqCst);
}

/// A device speaking another version of the protocol is not spoken to in
/// it; the window keeps a stream per connection for that device.
#[test]
fn a_device_speaking_another_version_is_left_to_a_stream_per_connection() {
    let directory = tempfile::tempdir().unwrap();
    let transport = transport(directory.path());
    let mut greeting = Outbound::default();
    let mut payload = HELLO.to_vec();
    payload.extend((VERSION + 1).to_be_bytes());
    greeting.push(Kind::Hello, 0, &payload);
    let reply = directory.path().join("reply");
    fs::write(&reply, greeting.bytes.make_contiguous()).unwrap();
    let mut command = Command::new("/bin/cat");
    command.arg(reply);
    let mut session = Session::with_link(spawn_link(command).unwrap()).unwrap();
    let (_client, socket) = UnixStream::pair().unwrap();
    session.open(
        1,
        Waiting::new(
            socket,
            transport.begin_stream(None, false, CarrierDiagnostics::Ssh),
        ),
        Instant::now(),
    );
    let mut read = Err(io::ErrorKind::WouldBlock.into());
    for _ in 0..100 {
        read = session.read(&transport.device);
        if read.is_err() {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(read.is_err());
    let (ended, waiting) = settle(session.end(), &transport);
    assert!(matches!(ended, Ended::Unsupported));
    assert_eq!(waiting.len(), 1);
}

/// A daemon that sends a reply larger than the sockets hold and closes at
/// once: the client still reads all of it, however slowly it reads.
#[test]
fn a_reply_sent_just_before_the_daemon_closes_arrives_whole() {
    const REPLY: usize = 1024 * 1024;
    let bridge = Bridge::start(|_| {
        device(Arc::new(|| {
            let (ours, daemon) =
                UnixStream::pair().map_err(|error| Refusal::Failed(error.to_string()))?;
            thread::spawn(move || {
                let mut daemon = daemon;
                let _ = daemon.write_all(&vec![9u8; REPLY]);
                // Closed entirely, not half closed.
            });
            Ok(ours)
        }))
    });
    let mut stream = bridge.connect();
    // Read slowly, so the end arrives while some of the reply still waits
    // to be written to this socket.
    let mut received = 0;
    let mut buffer = vec![0u8; 16 * 1024];
    loop {
        thread::sleep(Duration::from_millis(5));
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => received += count,
            Err(error) => assert_eq!(error.kind(), io::ErrorKind::Interrupted, "{error}"),
        }
    }
    assert_eq!(received, REPLY);
}

/// What the other side is told of a stream, except for how much room it has.
fn told(outbound: &Outbound) -> Vec<(Kind, Vec<u8>)> {
    let mut decoder = Decoder::default();
    decoder.extend(&outbound.bytes.iter().copied().collect::<Vec<_>>());
    std::iter::from_fn(|| decoder.next().unwrap())
        .filter(|frame| frame.kind != Kind::Credit)
        .map(|frame| (frame.kind, frame.payload))
        .collect()
}

fn typed(keys: &[u8]) -> Frame {
    Frame {
        kind: Kind::Data,
        stream: 7,
        payload: keys.to_vec(),
    }
}

/// The other side has written that many bytes to its socket.
fn written(bytes: u32) -> Frame {
    Frame {
        kind: Kind::Credit,
        stream: 7,
        payload: bytes.to_be_bytes().to_vec(),
    }
}

/// A service that is replaced says so and closes its connections. Keys typed
/// at that moment no longer reach it, and must not cost the window its last
/// words: from them it knows that the keys can be sent again.
#[test]
fn what_a_service_said_last_arrives_though_the_window_was_still_writing() {
    for read_by_the_service in [None, Some(false), Some(true)] {
        let (ours, mut service) = UnixStream::pair().unwrap();
        let mut relay = Relay::new(ours).unwrap();
        let mut outbound = Outbound::default();
        // Some keys it took, some it left unread.
        if let Some(read) = read_by_the_service {
            assert!(!relay.apply(&typed(b"keys"), 7, &mut outbound).unwrap());
            if read {
                service.read_exact(&mut [0; 4]).unwrap();
            }
        }
        service.write_all(b"leaving").unwrap();
        drop(service);
        // And some came too late.
        assert!(!relay.apply(&typed(b"more"), 7, &mut outbound).unwrap());
        assert!(!relay.apply(&typed(b"keys"), 7, &mut outbound).unwrap());
        while !(relay.read_done && relay.write_done) {
            let mut descriptors = [relay.pollfd(&outbound)];
            poll(&mut descriptors, Some(Duration::from_secs(5))).unwrap();
            assert_ne!(descriptors[0].revents, 0, "the stream never ends");
            let pumped = relay.pump(7, descriptors[0].revents, &mut outbound);
            assert!(matches!(pumped, Pumped::Open));
        }
        assert!(relay.apply(&written(7), 7, &mut outbound).unwrap());
        assert_eq!(
            told(&outbound),
            [
                (Kind::Data, b"leaving".to_vec()),
                (Kind::Eof, Vec::new()),
                (Kind::Close, vec![0]),
            ]
        );
    }
}

/// The service gets everything a window wrote before it was closed, and until
/// it has, somebody takes what it says itself: else each could wait for the
/// other.
#[test]
fn a_closed_window_leaves_once_all_it_wrote_has_arrived() {
    let (ours, mut window) = UnixStream::pair().unwrap();
    let mut relay = Relay::new(ours).unwrap();
    let mut outbound = Outbound::default();
    window.write_all(b"keys").unwrap();
    drop(window);
    let closed = libc::POLLIN | libc::POLLHUP;
    for _ in 0..2 {
        let pumped = relay.pump(7, closed, &mut outbound);
        assert!(matches!(pumped, Pumped::Open));
    }
    let typed_keys = [(Kind::Data, b"keys".to_vec()), (Kind::Eof, Vec::new())];
    assert_eq!(told(&outbound), typed_keys);
    // It waits for the other side alone, or its loop would never rest.
    assert_eq!(relay.pollfd(&outbound).fd, -1);
    outbound = Outbound::default();
    for _ in 0..8 {
        let much = typed(&[7; WINDOW / 4]);
        assert!(!relay.apply(&much, 7, &mut outbound).unwrap());
    }
    assert!(!relay.apply(&written(3), 7, &mut outbound).unwrap());
    assert!(told(&outbound).is_empty());
    assert!(relay.apply(&written(1), 7, &mut outbound).unwrap());
    assert_eq!(told(&outbound), [(Kind::Close, vec![0])]);
}

/// Once all that a service said is passed on, and it is gone, what the
/// window still sends ends the stream there too.
#[test]
fn a_window_that_writes_to_a_service_long_gone_hears_the_end() {
    let (ours, service) = UnixStream::pair().unwrap();
    let mut relay = Relay::new(ours).unwrap();
    let mut outbound = Outbound::default();
    service.shutdown(std::net::Shutdown::Write).unwrap();
    assert!(matches!(
        relay.pump(7, libc::POLLIN, &mut outbound),
        Pumped::Open
    ));
    drop(service);
    assert!(relay.apply(&typed(b"keys"), 7, &mut outbound).unwrap());
    assert_eq!(
        told(&outbound),
        [(Kind::Eof, Vec::new()), (Kind::Close, vec![0])]
    );
}

/// A window that closes while its service is still busy sending: the service
/// gets rid of the rest and reads what the window wrote, however much waits
/// in both directions.
#[test]
fn a_closed_window_never_leaves_its_service_waiting() {
    let (finished, done) = mpsc::channel();
    let bridge = Bridge::start(move |_| {
        let finished = finished.clone();
        device(Arc::new(move || {
            let (ours, daemon) =
                UnixStream::pair().map_err(|error| Refusal::Failed(error.to_string()))?;
            let finished = finished.clone();
            thread::spawn(move || {
                let _ = io::copy(&mut &daemon, &mut &daemon);
                let _ = finished.send(());
            });
            Ok(ours)
        }))
    });
    let mut stream = bridge.connect();
    stream
        .set_write_timeout(Some(Duration::from_millis(300)))
        .unwrap();
    // More than fits on the way there and back, so both directions are full.
    let _ = stream.write_all(&vec![7u8; 8 * 1024 * 1024]);
    drop(stream);
    done.recv_timeout(Duration::from_secs(10)).unwrap();
}

/// A device whose window says only what a test has it say, by a clock that
/// only the test moves.
pub(super) struct Attended {
    pub(super) window: UnixStream,
    pub(super) decoder: packed::Unpacker,
    daemons: mpsc::Receiver<UnixStream>,
    ahead: Arc<Mutex<Duration>>,
    pub(super) session: thread::JoinHandle<io::Result<()>>,
}

impl Attended {
    pub(super) fn start() -> Self {
        Self::served(|session, open, clock| serve_by(session, open, || false, clock).map(drop))
    }

    /// One whose session `serve` serves to its end.
    pub(super) fn served(
        serve: impl FnOnce(Bridged, Open, Box<dyn Fn() -> Instant>) -> io::Result<()> + Send + 'static,
    ) -> Self {
        let (window, device) = UnixStream::pair().unwrap();
        // Only a failure waits this long.
        window
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let (sender, daemons) = mpsc::channel();
        let sender = Mutex::new(sender);
        let ahead = Arc::new(Mutex::new(Duration::ZERO));
        let clock = {
            let (ahead, started) = (ahead.clone(), Instant::now());
            move || started + *ahead.lock().unwrap()
        };
        let session = thread::spawn(move || {
            let session = Bridged::new(file(device.try_clone().unwrap()), file(device));
            let open: Open = Arc::new(move || {
                let (ours, daemon) = UnixStream::pair().unwrap();
                sender.lock().unwrap().send(daemon).unwrap();
                Ok(ours)
            });
            serve(session, open, Box::new(clock))
        });
        let mut attended = Self {
            window,
            decoder: packed::Unpacker::default(),
            daemons,
            ahead,
            session,
        };
        attended.say(Kind::Hello, 0, &hello());
        attended
    }

    pub(super) fn say(&mut self, kind: Kind, stream: u32, payload: &[u8]) {
        let mut outbound = Outbound::default();
        outbound.push(kind, stream, payload);
        self.window
            .write_all(outbound.bytes.make_contiguous())
            .unwrap();
    }

    /// What the device says next, unless it ended the session.
    pub(super) fn frame(&mut self) -> Option<Frame> {
        let mut buffer = [0; 4096];
        loop {
            if let Some(frame) = self.decoder.next().unwrap() {
                return Some(frame);
            }
            match self.window.read(&mut buffer) {
                Ok(0) => return None,
                Ok(count) => self.decoder.arriving.extend(&buffer[..count]),
                Err(error) => assert_eq!(error.kind(), io::ErrorKind::Interrupted, "{error}"),
            }
        }
    }

    /// Whether the device says `kind` before it ends the session.
    pub(super) fn hears(&mut self, kind: Kind) -> bool {
        while let Some(frame) = self.frame() {
            if frame.kind == kind {
                return true;
            }
        }
        false
    }

    /// Opens a stream and returns the daemon's end of it.
    pub(super) fn open(&mut self, stream: u32) -> UnixStream {
        self.say(Kind::Open, stream, &[]);
        assert!(self.hears(Kind::Opened));
        self.daemons.recv().unwrap()
    }

    pub(super) fn ping(&mut self) {
        self.say(Kind::Ping, 0, &[0; 8]);
        assert!(self.hears(Kind::Pong));
    }

    fn pass(&self, time: Duration) {
        *self.ahead.lock().unwrap() += time;
    }

    /// Has the daemon say something, which also has the device look at the
    /// clock. Returns whether it reached the window.
    fn relays(&mut self, mut daemon: &UnixStream) -> bool {
        // Refused once the device has ended the session.
        let _ = daemon.write_all(b"!");
        self.hears(Kind::Data)
    }
}

const MOMENT: Duration = Duration::from_secs(1);

/// The daemon learns that a window is gone as it does when the link drops:
/// its connections end.
#[test]
fn a_window_that_pinged_and_fell_silent_is_taken_for_gone() {
    let mut window = Attended::start();
    let daemon = window.open(1);
    window.ping();
    window.pass(WINDOW_GONE - MOMENT);
    assert!(window.relays(&daemon), "a stall ended the session early");
    window.ping();
    window.pass(WINDOW_GONE - MOMENT);
    assert!(window.relays(&daemon), "a ping did not count");

    window.pass(MOMENT);
    assert!(!window.relays(&daemon), "a silent window was kept");
    window.session.join().unwrap().unwrap();
    // A reset where what the daemon said last was never read.
    assert!((&daemon).read(&mut [0; 1]).map_or_else(
        |error| error.kind() == io::ErrorKind::ConnectionReset,
        |count| count == 0
    ));
}

/// A ping can wait behind an upload for as long as that takes.
#[test]
fn part_of_a_long_upload_shows_that_the_window_is_there() {
    let mut window = Attended::start();
    let daemon = window.open(1);
    window.ping();
    let mut upload = Outbound::default();
    upload.push(Kind::Data, 1, &[7; 1024]);
    let upload = upload.bytes.make_contiguous();
    let (first, rest) = upload.split_at(100);
    window.pass(WINDOW_GONE - MOMENT);
    window.window.write_all(first).unwrap();
    // The device takes that in before it relays this.
    assert!(window.relays(&daemon));
    window.pass(WINDOW_GONE - MOMENT);
    assert!(window.relays(&daemon), "a frame under way did not count");
    window.window.write_all(rest).unwrap();
    let mut received = [0; 1024];
    (&daemon).read_exact(&mut received).unwrap();
    assert_eq!(received, [7; 1024]);
}

#[test]
fn a_window_that_never_pings_is_never_taken_for_gone() {
    let mut window = Attended::start();
    let daemon = window.open(1);
    window.pass(WINDOW_GONE * 10);
    assert!(window.relays(&daemon));
}

/// A window stops pinging once its last stream is done, so its silence then
/// says nothing: neither while the daemon is still being written what the
/// window sent, nor when it opens another much later.
#[test]
fn a_window_without_streams_may_be_silent() {
    let mut window = Attended::start();
    let daemon = window.open(1);
    // More than a socket holds, so the rest waits in the device.
    let sent = vec![7; WINDOW];
    for part in sent.chunks(MAX_PAYLOAD) {
        window.say(Kind::Data, 1, part);
    }
    window.say(Kind::Close, 1, &[0]);
    window.ping();
    window.pass(WINDOW_GONE * 2);
    let mut received = Vec::new();
    daemon
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    (&daemon).read_to_end(&mut received).unwrap();
    assert_eq!(received.len(), sent.len());

    window.pass(WINDOW_GONE * 2);
    let daemon = window.open(2);
    assert!(window.relays(&daemon));
}

/// The daemon reads the words that came with the request before all others,
/// and the window learns that they are there and gets their room back.
#[test]
fn a_daemon_is_given_what_came_with_the_request() {
    let mut window = Attended::start();
    window.say(Kind::Open, 1, b"greeting, ");
    let mut said = std::iter::from_fn(|| window.frame())
        .skip_while(|frame| frame.kind != Kind::Opened)
        .map(|frame| (frame.kind, frame.payload));
    let ten = 10_u32.to_be_bytes().to_vec();
    assert_eq!(said.next(), Some((Kind::Opened, ten.clone())));
    assert_eq!(said.next(), Some((Kind::Credit, ten)));
    drop(said);
    let mut daemon = window.daemons.recv().unwrap();
    window.say(Kind::Data, 1, b"request");
    let mut received = [0; 17];
    daemon.read_exact(&mut received).unwrap();
    assert_eq!(&received, b"greeting, request");
}

/// What a window goes on to say while the daemon is being connected to isn't
/// lost, nor is that it has nothing more to say.
#[test]
fn a_daemon_is_given_what_was_said_while_it_was_connected_to() {
    let mut window = Attended::start();
    let mut at_once = Outbound::default();
    at_once.push(Kind::Open, 1, b"greeting, ");
    at_once.push(Kind::Data, 1, b"request");
    at_once.push(Kind::Eof, 1, &[]);
    window
        .window
        .write_all(at_once.bytes.make_contiguous())
        .unwrap();
    let mut said = std::iter::from_fn(|| window.frame())
        .skip_while(|frame| frame.kind != Kind::Opened)
        .map(|frame| (frame.kind, frame.payload));
    let count = |bytes: u32| bytes.to_be_bytes().to_vec();
    assert_eq!(said.next(), Some((Kind::Opened, count(10))));
    assert_eq!(said.next(), Some((Kind::Credit, count(17))));
    drop(said);
    let mut received = Vec::new();
    let mut daemon = window.daemons.recv().unwrap();
    daemon.read_to_end(&mut received).unwrap();
    assert_eq!(received, b"greeting, request");
}

/// A window that went on to another session says there what it had said here.
#[test]
fn no_daemon_is_told_what_came_with_a_request_that_was_given_up() {
    let mut window = Attended::start();
    let mut both = Outbound::default();
    both.push(Kind::Open, 1, b"greeting");
    both.push(Kind::Close, 1, &[0]);
    window
        .window
        .write_all(both.bytes.make_contiguous())
        .unwrap();
    assert_ends(&mut window.daemons.recv().unwrap());
}

/// The longest silence of a window that comes back: a ping just before the
/// stall, SSH there on the point of giving up, and TCP waiting as long again
/// before it next tries.
#[test]
fn a_window_is_kept_through_any_stall_its_ssh_survives() {
    let last = Instant::now();
    let mut heard = Heard { last, pings: true };
    let resumed = last + PING_INTERVAL + SSH_GIVES_UP * 2;
    assert!(heard.gone_at(true).unwrap() > resumed);
    heard.note(true, resumed);
    assert_eq!(heard.gone_at(true), Some(resumed + WINDOW_GONE));
    heard.note(false, resumed + MOMENT);
    assert_eq!(heard.gone_at(true), Some(resumed + WINDOW_GONE));
    assert_eq!(heard.gone_at(false), None);
}
