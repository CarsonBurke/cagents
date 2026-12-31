use super::super::{
    tests::{Bridge, answering, assert_ends, device},
    *,
};
use super::*;
use crate::{
    control::ControlClient,
    model::{BootId, DaemonTurn, HostIncarnation, HostSessionId, TerminalId},
    terminal::ipc::{ResumeCursor, capabilities::read_hello},
};
use std::sync::atomic::{AtomicBool, Ordering};

fn proof(host: &str) -> HostSessionProof {
    HostSessionProof {
        host_session_id: HostSessionId::new(host),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("incarnation"),
    }
}

/// The daemons of a device, one after another.
fn turn(turn: u8) -> DaemonTurn {
    turn.to_string().parse().unwrap()
}

fn device_id(last: u8) -> DeviceId {
    format!("00000000-0000-0000-0000-0000000000{last:02}")
        .parse()
        .unwrap()
}

/// What a client says first, once `change` made it another than the control
/// client's.
fn greeting(change: impl FnOnce(&mut Trailer, &mut ClientEnvelope)) -> Vec<u8> {
    let mut offer = Trailer {
        capabilities: Capabilities::for_control_client(),
        device_id: None,
        turn: None,
    };
    let mut envelope = ClientEnvelope {
        version: PROTOCOL_VERSION,
        request_id: 1,
        proof: None,
        request: ClientRequest::Connect {
            expected_host: None,
            resume: Vec::new(),
        },
    };
    change(&mut offer, &mut envelope);
    let mut frame = Vec::new();
    write_frame(&mut frame, &offer.with_frame(envelope)).unwrap();
    frame
}

fn plain() -> Vec<u8> {
    greeting(|_, _| {})
}

/// What the daemon of the `number`th turn answers `greeting`.
fn answer(greeting: &[u8], number: u8) -> Vec<u8> {
    let hello = read_hello::<ClientEnvelope>(&mut &*greeting, LONGEST)
        .unwrap()
        .unwrap();
    let offer = hello.capabilities.unwrap().unwrap();
    let envelope = ServerEnvelope {
        version: hello.envelope.version,
        request_id: Some(hello.envelope.request_id),
        proof: proof("host"),
        message: ServerMessage::Response {
            response: ServerResponse::Connected {
                proof: proof("host"),
                resumed: Vec::new(),
            },
        },
    };
    let trailer = Trailer {
        // As for everyone who isn't a person's shell.
        capabilities: offer.without(Capability::PersonStanding),
        device_id: offer
            .contains(Capability::DeviceIdentity)
            .then(|| device_id(1)),
        turn: Some(turn(number)),
    };
    let mut frame = Vec::new();
    write_frame(&mut frame, &trailer.with_frame(envelope)).unwrap();
    frame
}

#[track_caller]
fn hears(stream: &mut UnixStream, words: &[u8]) {
    let mut heard = vec![0; words.len()];
    stream.read_exact(&mut heard).unwrap();
    assert!(heard == words, "it heard something else");
}

/// A bridge to a device whose daemon the test plays.
struct Played {
    bridge: Bridge,
    daemons: mpsc::Receiver<UnixStream>,
    /// Whether the device finds no daemon.
    absent: Arc<AtomicBool>,
}

impl Played {
    fn start() -> Self {
        let (sender, daemons) = mpsc::channel();
        let sender = Arc::new(Mutex::new(sender));
        let absent = Arc::new(AtomicBool::new(false));
        let gone = absent.clone();
        let bridge = Bridge::start(move |_| {
            let (sender, gone) = (sender.clone(), gone.clone());
            device(Arc::new(move || {
                if gone.load(Ordering::SeqCst) {
                    return Err(Refusal::Absent);
                }
                let (ours, daemon) = UnixStream::pair().unwrap();
                daemon
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                sender.lock().unwrap().send(daemon).unwrap();
                Ok(ours)
            }))
        });
        Self {
            bridge,
            daemons,
            absent,
        }
    }

    /// A connection that said `words`, and the daemon's end of it.
    fn connect(&self, words: &[u8]) -> (UnixStream, UnixStream) {
        let mut client = self.bridge.connect();
        client.write_all(words).unwrap();
        let mut daemon = self.daemons.recv_timeout(Duration::from_secs(10)).unwrap();
        hears(&mut daemon, words);
        (client, daemon)
    }

    /// One whose greeting the daemon of the `number`th turn answered, wherever
    /// the client had it from.
    fn greeted(&self, number: u8) -> (UnixStream, UnixStream) {
        let (mut client, mut daemon) = self.connect(&plain());
        daemon.write_all(&answer(&plain(), number)).unwrap();
        // Passed on only once the answer has been compared.
        daemon.write_all(b"!").unwrap();
        hears(&mut client, &answer(&plain(), number));
        hears(&mut client, b"!");
        (client, daemon)
    }

    /// Whether whoever says `words` waits for the daemon to answer.
    fn asks_the_daemon(&self, words: &[u8]) -> bool {
        let (mut client, mut daemon) = self.connect(words);
        daemon.write_all(b"daemon").unwrap();
        let mut heard = [0; 6];
        client.read_exact(&mut heard).unwrap();
        // A daemon that ends a connection before its client does is doubted.
        drop(client);
        let _ = daemon.read_to_end(&mut Vec::new());
        heard == *b"daemon"
    }
}

/// A greeting is answered before the daemon has said a word, so the first
/// request is with the daemon as soon as the greeting. The daemon's own answer
/// isn't passed on again.
#[test]
fn a_greeting_is_answered_without_waiting_for_the_daemon() {
    let device = Played::start();
    let (mut open, _daemon) = device.greeted(1);

    // Another client's, that offers less and numbers its requests otherwise.
    let words = greeting(|offer, envelope| {
        offer.capabilities = Capabilities::only(Capability::DeviceIdentity)
            .with(Capability::PersonStanding)
            .with(Capability::DaemonLeaving);
        offer.device_id = Some(device_id(1));
        envelope.request_id = 7;
        envelope.request = ClientRequest::Connect {
            expected_host: Some(proof("host")),
            resume: Vec::new(),
        };
    });
    let (mut client, mut daemon) = device.connect(&words);
    hears(&mut client, &answer(&words, 1));
    client.write_all(b"request").unwrap();
    hears(&mut daemon, b"request");

    let mut reply = answer(&words, 1);
    reply.extend(b"reply");
    let (first, rest) = reply.split_at(9);
    daemon.write_all(first).unwrap();
    daemon.write_all(rest).unwrap();
    hears(&mut client, b"reply");
    client.write_all(b"again").unwrap();
    hears(&mut daemon, b"again");
    daemon.write_all(b"and again").unwrap();
    hears(&mut client, b"and again");

    // One that leaves without having read it.
    let (client, mut daemon) = device.connect(&plain());
    drop(client);
    assert_ends(&mut daemon);
    open.write_all(b"still there").unwrap();
    let (_client, _daemon) = device.greeted(1);
}

/// What the daemon might answer otherwise, or refuse, it is asked.
#[test]
fn whatever_else_a_greeting_says_is_left_to_the_daemon() {
    let connect = |expected_host, resume| ClientRequest::Connect {
        expected_host,
        resume,
    };
    let mut strange = plain();
    strange.push(0);
    let length = (strange.len() - PREFIX) as u32;
    strange[..PREFIX].copy_from_slice(&length.to_be_bytes());
    let others = [
        ("a frame with more behind it", strange),
        ("no greeting", b"\0\0\0\x05hello".to_vec()),
        ("no frame", b"hello, daemon".to_vec()),
        (
            "another version",
            greeting(|_, envelope| envelope.version -= 1),
        ),
        (
            "an identity of its own",
            greeting(|_, envelope| envelope.proof = Some(proof("host"))),
        ),
        (
            "something to resume",
            greeting(|_, envelope| {
                let cursor = ResumeCursor {
                    terminal_id: TerminalId::new(),
                    generation: 0,
                    event_sequence: 0,
                };
                envelope.request = connect(None, vec![cursor]);
            }),
        ),
        (
            "another host",
            greeting(|_, envelope| envelope.request = connect(Some(proof("another")), Vec::new())),
        ),
        (
            "another device",
            greeting(|offer, _| offer.device_id = Some(device_id(2))),
        ),
        (
            "something the daemon wasn't offered yet",
            greeting(|offer, _| {
                offer.capabilities = offer.capabilities.with(Capability::AttachCheckedTerminal);
            }),
        ),
    ];
    for (what, words) in others {
        let device = Played::start();
        let _open = device.greeted(1);
        assert!(device.asks_the_daemon(&words), "{what}");
    }
    let device = Played::start();
    let _open = device.greeted(1);
    assert!(!device.asks_the_daemon(&plain()));
}

/// Without another connection to it, nobody would notice that the daemon was
/// replaced.
#[test]
fn the_daemon_is_asked_when_nobody_else_is_connected() {
    let device = Played::start();
    let (client, mut daemon) = device.greeted(1);
    drop(client);
    assert_ends(&mut daemon);
    let (mut client, mut daemon) = device.connect(&plain());
    daemon.write_all(&answer(&plain(), 2)).unwrap();
    hears(&mut client, &answer(&plain(), 2));
}

/// A connection whose daemon isn't the one it was told of ends before it hears
/// anything of it. Those after it ask.
#[test]
fn nothing_is_heard_of_another_daemon_than_was_told() {
    let device = Played::start();
    let _open = device.greeted(1);
    let (mut client, mut daemon) = device.connect(&plain());
    hears(&mut client, &answer(&plain(), 1));
    let mut words = answer(&plain(), 2);
    words.extend(b"from another daemon");
    daemon.write_all(&words).unwrap();
    assert_ends(&mut client);
    assert!(device.asks_the_daemon(&plain()));
}

/// A daemon that ends a connection may be about to go. Once it answers again,
/// it is known by the connections it still has.
#[test]
fn a_daemon_that_ended_a_connection_is_asked_once_more() {
    let device = Played::start();
    let (mut ended, daemon) = device.greeted(1);
    let _open = device.greeted(1);
    drop(daemon);
    assert_ends(&mut ended);
    assert!(device.asks_the_daemon(&plain()));

    let (client, mut daemon) = device.greeted(1);
    drop(client);
    assert_ends(&mut daemon);
    assert!(!device.asks_the_daemon(&plain()));
}

/// The client has gone on by then, so its connection ends, and says why.
#[test]
fn a_connection_ends_when_the_device_finds_no_daemon_after_all() {
    let device = Played::start();
    let _open = device.greeted(1);
    device.absent.store(true, Ordering::SeqCst);
    let mut client = device.bridge.connect();
    client.write_all(&plain()).unwrap();
    hears(&mut client, &answer(&plain(), 1));
    assert_ends(&mut client);
    let stream = device.bridge.transport.newest_stream().unwrap();
    assert!(stream.failure().daemon_missing);

    device.absent.store(false, Ordering::SeqCst);
    assert!(device.asks_the_daemon(&plain()));
}

/// 0.2.25 and older drop what is said on a stream that they are still opening,
/// so the daemon would never hear the request.
#[test]
fn an_older_device_has_its_daemon_asked_every_time() {
    let bridge = Bridge::start(|_| {
        let mut turns = 0;
        answering(move |frame, outbound| match frame.kind {
            Kind::Open => outbound.push(Kind::Opened, frame.stream, &[]),
            Kind::Data => {
                turns += 1;
                outbound.push(Kind::Data, frame.stream, &answer(&frame.payload, turns));
            }
            _ => {}
        })
    });
    let mut open = Vec::new();
    for turn in 1..=3 {
        let mut client = bridge.connect();
        client.write_all(&plain()).unwrap();
        hears(&mut client, &answer(&plain(), turn));
        open.push(client);
    }
}

/// The bridge on the device hands its sessions on to whichever version is
/// installed, and that can be an older one.
#[test]
fn a_device_that_goes_back_to_an_older_version_is_noticed() {
    let bridge = Bridge::start(|_| {
        let mut opened = 0;
        answering(move |frame, outbound| match frame.kind {
            Kind::Open => {
                opened += 1;
                if opened > 1 {
                    outbound.push(Kind::Opened, frame.stream, &[]);
                    return;
                }
                let taken = (frame.payload.len() as u32).to_be_bytes();
                outbound.push(Kind::Opened, frame.stream, &taken);
                outbound.push(Kind::Data, frame.stream, &answer(&frame.payload, 1));
            }
            Kind::Data => outbound.push(Kind::Data, frame.stream, &answer(&frame.payload, 2)),
            _ => {}
        })
    });
    let clients = [Some(1), None, Some(2), Some(2)].map(|turn| {
        let mut client = bridge.connect();
        client.write_all(&plain()).unwrap();
        hears(&mut client, &answer(&plain(), turn.unwrap_or(1)));
        if turn.is_none() {
            assert_ends(&mut client);
        }
        client
    });
    drop(clients);
}

/// What a control client says and expects is what is answered here.
#[test]
fn a_control_client_is_answered() {
    let device = Played::start();
    let _open = device.greeted(1);
    let client = ControlClient::from_stream(device.bridge.connect()).unwrap();
    assert_eq!(client.run().turn, Some(turn(1)));
    assert_eq!(client.device_id(), Some(device_id(1)));
}

/// A session that only the test reads from, and one connection on it whose
/// greeting the daemon has answered.
struct Watched {
    session: Session,
    device: Device,
    daemons: mpsc::Receiver<UnixStream>,
    /// Kept so that nothing ends.
    open: Vec<UnixStream>,
}

impl Watched {
    fn start(now: Instant) -> Self {
        let (sender, daemons) = mpsc::channel();
        let sender = Mutex::new(sender);
        let link = device(Arc::new(move || {
            let (ours, daemon) = UnixStream::pair().unwrap();
            sender.lock().unwrap().send(daemon).unwrap();
            Ok(ours)
        }));
        let mut watched = Self {
            session: Session::with_link(link).unwrap(),
            device: Device {
                name: "fixture".into(),
                host: "fixture".into(),
                executable: "cagents".into(),
            },
            daemons,
            open: Vec::new(),
        };
        assert!(!watched.answers(1, now));
        let mut daemon = watched.daemons.recv().unwrap();
        daemon.write_all(&answer(&plain(), 1)).unwrap();
        watched.open.push(daemon);
        watched.reads_until(|session| {
            session
                .connected
                .get(&1)
                .is_some_and(|open| open.daemon.is_some())
        });
        watched
    }

    /// Whether a greeting is answered without asking the daemon.
    fn answers(&mut self, id: u32, now: Instant) -> bool {
        let (mut client, socket) = UnixStream::pair().unwrap();
        client.write_all(&plain()).unwrap();
        self.open.push(client);
        let status = Arc::new(StreamStatus::new(None, false, CarrierDiagnostics::Ssh));
        self.session.open(id, Waiting::new(socket, status), now);
        self.session
            .outbound
            .flush(&mut self.session.link.input)
            .unwrap();
        self.session.connected.contains_key(&id)
    }

    fn reads_until(&mut self, done: impl Fn(&Session) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done(&self.session) {
            assert!(Instant::now() < deadline);
            self.session.read(&self.device).unwrap();
            thread::sleep(Duration::from_millis(1));
        }
    }
}

/// A connection that was answered here has gone on by the time its session is
/// given up, and can't be opened on another.
#[test]
fn nobody_is_answered_for_a_device_that_may_be_out_of_reach() {
    let now = Instant::now();
    let mut watched = Watched::start(now);
    assert!(watched.answers(2, now));
    // The device has yet to say that it opened that.
    assert!(watched.answers(3, now + DOUBT / 2));
    assert!(!watched.answers(4, now + DOUBT));
    watched.reads_until(|session| session.connected.contains_key(&4));
    assert!(watched.answers(5, now + DOUBT));

    watched.session.woke(now, 9);
    assert!(!watched.answers(6, now));
    watched.reads_until(|session| session.connected.contains_key(&6));
    assert!(watched.answers(7, now));
}

fn asked() -> Asked {
    Asked::read(&plain()).unwrap()
}

/// Has the daemon of the `number`th turn answer someone it was asked by.
fn learns(stand_in: &mut StandIn, number: u8) -> Reply {
    stand_in.hear(&mut Greeted::new(asked()), &mut answer(&plain(), number))
}

/// A daemon that hangs would otherwise seem to answer.
#[test]
fn a_daemon_that_keeps_everyone_waiting_is_not_answered_for() {
    let mut stand_in = StandIn::default();
    learns(&mut stand_in, 1);
    let now = Instant::now();
    let answers = |stand_in: &mut StandIn, now| stand_in.answer(&asked(), now, |_| true).is_some();
    assert!(answers(&mut stand_in, now));
    stand_in.answered(now);
    stand_in.answered(now + PATIENCE / 2);
    assert!(answers(&mut stand_in, now + PATIENCE / 2));
    assert!(!answers(&mut stand_in, now + PATIENCE));
    // Not only for as long as that.
    assert!(!answers(&mut stand_in, now + PATIENCE * 2));
    learns(&mut stand_in, 1);
    assert!(answers(&mut stand_in, now + PATIENCE * 2));
}

/// Those told the same before it was known to be wrong count as one mistake.
#[test]
fn a_daemon_that_time_and_again_says_something_else_is_left_to_answer() {
    let mut stand_in = StandIn::default();
    let now = Instant::now();
    for number in 1..=MISTAKES {
        learns(&mut stand_in, number);
        let told = [(); 2].map(|()| stand_in.answer(&asked(), now, |_| true).unwrap().1);
        for mut greeted in told {
            let mut said = answer(&plain(), number + 1);
            let reply = stand_in.hear(&mut greeted, &mut said);
            assert_eq!(reply, Reply::Contradiction);
            assert!(said.is_empty());
        }
    }
    learns(&mut stand_in, MISTAKES + 1);
    assert!(stand_in.answer(&asked(), now, |_| true).is_none());
}

/// However the daemon's answer arrives, the client has it once and whole, and
/// what follows it too.
#[test]
fn an_answer_in_pieces_is_given_once() {
    let whole = answer(&plain(), 1);
    let mut stand_in = StandIn::default();
    learns(&mut stand_in, 1);
    for cut in 0..=whole.len() {
        for told in [true, false] {
            let mut greeted = Greeted::new(asked());
            let mut given = Vec::new();
            if told {
                (given, greeted) = stand_in.answer(&asked(), Instant::now(), |_| true).unwrap();
            }
            let mut first = whole[..cut].to_vec();
            let mut rest = [&whole[cut..], b"reply"].concat();
            let mut reply = stand_in.hear(&mut greeted, &mut first);
            given.extend(first);
            if cut < whole.len() {
                assert_eq!(reply, Reply::Part);
                reply = stand_in.hear(&mut greeted, &mut rest);
            }
            given.extend(rest);
            let held = if told { whole.len() } else { 0 };
            assert_eq!(reply, Reply::Answer { daemon: 1, held });
            assert!(given == [&whole[..], b"reply"].concat());
        }
    }
}

/// Clients differ in what they offer, and what one of them may be told can be
/// known from two others.
#[test]
fn what_the_daemon_agreed_to_with_each_is_taken_together() {
    let offers = |capabilities| greeting(|offer, _| offer.capabilities = capabilities);
    let (identity, leaving) = (Capability::DeviceIdentity, Capability::DaemonLeaving);
    let mut stand_in = StandIn::default();
    for capability in [identity, leaving] {
        let words = offers(Capabilities::only(capability));
        let mut greeted = Greeted::new(Asked::read(&words).unwrap());
        let reply = stand_in.hear(&mut greeted, &mut answer(&words, 1));
        assert_eq!(reply, Reply::Answer { daemon: 1, held: 0 });
    }
    let words = offers(Capabilities::only(identity).with(leaving));
    let asked = Asked::read(&words).unwrap();
    let (told, _) = stand_in.answer(&asked, Instant::now(), |_| true).unwrap();
    assert!(told == answer(&words, 1));
}
