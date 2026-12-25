use super::*;
use crate::agent_execution::Authority;
use crate::device_service::request_tests::proof;
use crate::device_service::{ReadyError, connect_carrying, request_read_on_socket_until};
use crate::terminal_ipc::{
    ClientEnvelope, ClientRequest, FrameCodec, MAX_FRAME_BYTES, PROTOCOL_VERSION, ProtocolError,
    ProtocolErrorCode, ServerEnvelope, ServerMessage, ServerResponse,
    capabilities::Capabilities,
    named::{Frame, NamedEnvelope, Operation as _},
    read_frame, write_frame,
};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

const WAIT: Duration = Duration::from_secs(5);

/// What the device does with an operation.
#[derive(Clone, Copy)]
enum Does {
    Answer,
    AnswerAndClose,
    Close,
    Nothing,
    Refuse(ProtocolErrorCode),
}

#[derive(Default)]
struct Seen {
    connections: usize,
    open: usize,
    /// Each time a connection said who asks.
    authentications: Vec<(usize, Authority)>,
    /// Each operation, with the connection it came on.
    operations: Vec<(usize, Operation)>,
    /// How many of them came as the editor's own request.
    from_editor: usize,
}

/// A device's daemon that answers each listing and file with the path asked
/// for, and lets no session in.
struct Device {
    socket: PathBuf,
    seen: Arc<Mutex<Seen>>,
    stopping: Arc<AtomicBool>,
    accepting: Option<thread::JoinHandle<()>>,
    _directory: Option<tempfile::TempDir>,
}

impl Device {
    /// `does` is given the connection and which of its operations this is.
    fn new(does: fn(usize, usize) -> Does) -> Self {
        Self::supporting(None, does)
    }

    fn supporting(capabilities: Option<Capabilities>, does: fn(usize, usize) -> Does) -> Self {
        let directory = tempfile::Builder::new().prefix("kr-").tempdir().unwrap();
        let mut device = Self::at(directory.path().join("daemon.sock"), capabilities, does);
        device._directory = Some(directory);
        device
    }

    fn at(
        socket: PathBuf,
        capabilities: Option<Capabilities>,
        does: fn(usize, usize) -> Does,
    ) -> Self {
        let listener: UnixListener = crate::descriptor::bind(&socket).unwrap();
        let seen = Arc::new(Mutex::new(Seen::default()));
        let stopping = Arc::new(AtomicBool::new(false));
        let (saw, stopped) = (seen.clone(), stopping.clone());
        let accepting = thread::spawn(move || {
            for peer in listener.incoming() {
                if stopped.load(Ordering::SeqCst) {
                    return;
                }
                let connection = {
                    let mut seen = saw.lock().unwrap();
                    seen.connections += 1;
                    seen.open += 1;
                    seen.connections - 1
                };
                let saw = saw.clone();
                thread::spawn(move || {
                    serve(peer.unwrap(), connection, capabilities, &saw, does);
                    saw.lock().unwrap().open -= 1;
                });
            }
        });
        Self {
            socket,
            seen,
            stopping,
            accepting: Some(accepting),
            _directory: None,
        }
    }

    /// As a person's window connects.
    fn connect(&self, carries: Carries) -> Result<ControlClient, ControlError> {
        let authority = Authority::default();
        let mut client = ControlClient::connect(&self.socket)?;
        if carries.says_who_asks(&authority) {
            client.authenticate(authority)?;
        }
        Ok(client)
    }

    fn open(&self, kept: &Arc<Kept>) -> Reader {
        Reader::open(Some(kept.clone()), |carries| self.connect(carries)).unwrap()
    }

    fn ask(
        &self,
        reader: &mut Reader,
        operation: Operation,
        within: Duration,
    ) -> Result<Reply, ControlError> {
        reader.request(
            operation,
            Some(Instant::now() + within),
            |carries| self.connect(carries),
            |error| error,
        )
    }

    fn file(&self, kept: &Arc<Kept>, path: &str) -> Result<String, ControlError> {
        let mut reader = self.open(kept);
        let connect = |carries| self.connect(carries);
        reader
            .read_file("/checkout".as_ref(), path.as_ref(), connect, |error| error)
            .map(|loaded| loaded.text)
    }

    fn read(&self, kept: &Arc<Kept>, path: &str) -> Result<Reply, ControlError> {
        self.ask(&mut self.open(kept), list(path), WAIT)
    }

    fn connections(&self) -> usize {
        self.seen.lock().unwrap().connections
    }

    /// The connections that said who asks.
    fn said_who(&self) -> Vec<usize> {
        let seen = self.seen.lock().unwrap();
        seen.authentications.iter().map(|(on, _)| *on).collect()
    }

    /// The connection each operation came on.
    fn went_on(&self) -> Vec<usize> {
        let seen = self.seen.lock().unwrap();
        seen.operations.iter().map(|(on, _)| *on).collect()
    }

    fn all_closed(&self) -> bool {
        eventually(|| self.seen.lock().unwrap().open == 0)
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&self.socket);
        let _ = self.accepting.take().unwrap().join();
    }
}

fn serve(
    mut peer: UnixStream,
    connection: usize,
    capabilities: Option<Capabilities>,
    seen: &Mutex<Seen>,
    does: fn(usize, usize) -> Does,
) {
    // A window that only looked whether the device answers says nothing.
    let Ok(Some(hello)) = read_frame::<ClientEnvelope>(&mut peer) else {
        return;
    };
    let welcome = message(
        hello.request_id,
        ServerMessage::Response {
            response: ServerResponse::Connected {
                proof: proof(),
                resumed: vec![],
            },
        },
    );
    match capabilities {
        Some(capabilities) => write_frame(&mut peer, &capabilities.with_frame(welcome)).unwrap(),
        None => write_frame(&mut peer, &welcome).unwrap(),
    }

    let (mut nth, mut said_who) = (0, false);
    let mut frames = FrameCodec::new(MAX_FRAME_BYTES);
    while let Ok(Some(frame)) = frames.read_decoding(&mut peer, Frame::<ClientEnvelope>::decode) {
        let (request_id, operation, from_editor) = match frame {
            Frame::Baseline(ClientEnvelope {
                request_id,
                request: ClientRequest::Authenticate { authority },
                ..
            }) => {
                let answer = match authority.token() {
                    None => ServerMessage::Response {
                        response: ServerResponse::Accepted,
                    },
                    Some(_) => refusal(ProtocolErrorCode::PermissionDenied),
                };
                said_who = true;
                let said = (connection, authority);
                seen.lock().unwrap().authentications.push(said);
                write_frame(&mut peer, &message(request_id, answer)).unwrap();
                continue;
            }
            Frame::Baseline(ClientEnvelope {
                request_id,
                request: ClientRequest::DeviceOperation { operation },
                ..
            }) => (request_id, operation, false),
            Frame::Named(frame) if frame.capability() == Some(editor::Request::CAPABILITY) => {
                let editor::Request::Read { root, path } = frame.decode_payload().unwrap() else {
                    panic!("only files are read as the editor does");
                };
                (frame.request_id, Operation::Read { root, path }, true)
            }
            _ => panic!("only device operations are sent here"),
        };
        assert!(
            said_who || Read::of(&operation).is_some(),
            "a change came before who asks: {operation:?}"
        );
        let text = match &operation {
            Operation::List { path } | Operation::Read { path, .. } => Some(answer(path)),
            _ => None,
        };
        {
            let mut seen = seen.lock().unwrap();
            seen.operations.push((connection, operation));
            seen.from_editor += usize::from(from_editor);
        }
        let mut respond = || match (&text, from_editor) {
            (Some(Reply::Text(text)), true) => {
                let loaded = editor::Loaded {
                    text: text.clone(),
                    revision: None,
                };
                let reply = NamedEnvelope::new(
                    PROTOCOL_VERSION,
                    request_id,
                    proof(),
                    editor::Request::CAPABILITY,
                    editor::Reply::Read(loaded),
                )
                .unwrap();
                write_frame(&mut peer, &reply.wire()).unwrap();
            }
            _ => {
                let response = ServerResponse::DeviceOperation {
                    reply: text.clone().unwrap_or(Reply::Saved),
                };
                let reply = message(request_id, ServerMessage::Response { response });
                write_frame(&mut peer, &reply).unwrap();
            }
        };
        let does = does(connection, nth);
        nth += 1;
        match does {
            Does::Answer => respond(),
            Does::AnswerAndClose => {
                respond();
                return;
            }
            Does::Close => return,
            Does::Nothing => {}
            Does::Refuse(code) => {
                write_frame(&mut peer, &message(request_id, refusal(code))).unwrap();
            }
        }
    }
}

fn message(request_id: u64, message: ServerMessage) -> ServerEnvelope {
    ServerEnvelope {
        version: PROTOCOL_VERSION,
        request_id: Some(request_id),
        proof: proof(),
        message,
    }
}

fn refusal(code: ProtocolErrorCode) -> ServerMessage {
    ServerMessage::Error(ProtocolError::new(code, "refused", false))
}

fn list(path: &str) -> Operation {
    Operation::List { path: path.into() }
}

fn write() -> Operation {
    Operation::Write {
        root: "/checkout".into(),
        path: "file".into(),
        expected: String::new(),
        content: "changed".into(),
    }
}

fn answer(path: &Path) -> Reply {
    Reply::Text(path.display().to_string())
}

fn eventually(condition: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + WAIT;
    while !condition() {
        if Instant::now() > deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(5));
    }
    true
}

#[test]
fn reads_in_turn_share_one_connection_and_need_not_say_who_asks() {
    let device = Device::new(|_, _| Does::Answer);
    let kept = Arc::<Kept>::default();
    for path in ["/one", "/two", "/three"] {
        assert_eq!(device.read(&kept, path).unwrap(), answer(path.as_ref()));
    }
    assert_eq!(device.connections(), 1);
    assert!(device.said_who().is_empty());
    assert_eq!(device.went_on(), [0, 0, 0]);
    kept.close();
}

#[test]
fn reads_made_at_once_each_have_a_connection() {
    let device = Device::new(|_, _| Does::Answer);
    let kept = Arc::<Kept>::default();
    let mut first = device.open(&kept);
    let mut second = device.open(&kept);
    // The first, still waiting to ask, holds up nothing.
    let answered = device.ask(&mut second, list("/second"), WAIT);
    assert_eq!(answered.unwrap(), answer("/second".as_ref()));
    let answered = device.ask(&mut first, list("/first"), WAIT);
    assert_eq!(answered.unwrap(), answer("/first".as_ref()));
    drop((first, second));
    assert_eq!(device.connections(), 2);
    assert_eq!(kept.held(), 2);

    // No more are kept than a pane's refresh uses.
    let readers: Vec<_> = (0..MOST + 2).map(|_| device.open(&kept)).collect();
    drop(readers);
    assert_eq!(kept.held(), MOST);
    kept.close();
    assert!(device.all_closed());
}

#[test]
fn a_change_is_sent_once_on_a_connection_made_for_it() {
    // The connection made for the change ends before its answer.
    let device = Device::new(|connection, _| match connection {
        1 => Does::Close,
        _ => Does::Answer,
    });
    let kept = Arc::<Kept>::default();
    device.read(&kept, "/before").unwrap();
    let mut reader = device.open(&kept);
    assert!(reader.unproven, "the reader has the kept connection");
    let error = device.ask(&mut reader, write(), WAIT).unwrap_err();
    assert!(error.is_connection_closed(), "{error}");
    drop(reader);
    assert_eq!(device.went_on(), [0, 1]);
    assert_eq!(device.said_who(), [1]);
    assert_eq!(kept.held(), 0);
}

#[test]
fn a_change_after_an_answered_read_has_a_connection_of_its_own() {
    let device = Device::new(|_, _| Does::Answer);
    let kept = Arc::<Kept>::default();
    let mut reader = device.open(&kept);
    for operation in [list("/one"), write(), write(), list("/two")] {
        device.ask(&mut reader, operation, WAIT).unwrap();
    }
    drop(reader);
    assert_eq!(device.went_on(), [0, 1, 2, 2]);
    assert_eq!(device.said_who(), [1, 2], "each change says who asks first");
    assert_eq!(kept.held(), 0, "a change's connection isn't kept");
}

#[test]
fn only_reads_by_the_person_leave_out_who_asks() {
    let person = Authority::default();
    assert!(!Carries::Reads.says_who_asks(&person));
    assert!(Carries::Anything.says_who_asks(&person));
    // One that can't be right still isn't the person's.
    for token in ["fixture-session", ""] {
        let session = Authority::session(token.into());
        assert!(Carries::Reads.says_who_asks(&session));
        assert!(Carries::Anything.says_who_asks(&session));
    }
}

#[test]
fn a_session_says_who_it_is_before_it_reads() {
    let device = Device::new(|_, _| Does::Answer);
    let soon = || Instant::now() + WAIT;
    let kept = Arc::<Kept>::default();
    let mut presented = Vec::new();
    for token in ["fixture-session", ""] {
        let session = Authority::session(token.into());
        let connect = |carries| {
            connect_carrying(
                carries,
                session.clone(),
                false,
                || Ok(device.socket.clone()),
                || panic!("a session never connects as the person"),
                |error| error.to_string(),
            )
        };
        // A session's window keeps none; it couldn't use them to skip this.
        assert!(Reader::open(Some(kept.clone()), connect).is_err());
        assert!(Reader::open(None, connect).is_err());
        for kept in [Some(kept.clone()), None] {
            let session = session.clone();
            request_read_on_socket_until(kept, &device.socket, session, list("/one"), soon())
                .unwrap_err();
        }
        presented.extend(std::iter::repeat_n(session, 4));
    }
    {
        let seen = device.seen.lock().unwrap();
        let said: Vec<_> = seen.authentications.iter().map(|(_, who)| who).collect();
        assert_eq!(said, presented.iter().collect::<Vec<_>>());
        assert!(seen.operations.is_empty(), "a refused session read");
    }
    assert_eq!(kept.held(), 0);

    let before = device.said_who().len();
    let connect = |carries| {
        connect_carrying(
            carries,
            Authority::default(),
            false,
            || panic!("a person's window uses the device's usual connection"),
            || ControlClient::connect(&device.socket).map_err(ReadyError::Control),
            |error| error.to_string(),
        )
    };
    let mut reader = Reader::open(Some(kept.clone()), connect).unwrap();
    let read = reader.request(list("/one"), None, connect, |error| error.to_string());
    assert_eq!(read.unwrap(), answer("/one".as_ref()));
    drop(reader);
    kept.renew();
    let person = Authority::default();
    let read = request_read_on_socket_until(
        Some(kept.clone()),
        &device.socket,
        person,
        list("/two"),
        soon(),
    );
    assert_eq!(read.unwrap(), answer("/two".as_ref()));
    assert_eq!(device.said_who().len(), before);

    // One that isn't kept, as to this computer, says so as it always did.
    drop(Reader::open(None, connect).unwrap());
    assert_eq!(device.said_who().len(), before + 1);
    kept.close();
}

#[test]
fn a_file_is_read_as_its_editor_does_on_a_kept_connection() {
    // An older device is asked for its text alone.
    for (capabilities, from_editor) in [(Some(Capabilities::supported()), 2), (None, 0)] {
        let device = Device::supporting(capabilities, |_, _| Does::Answer);
        let kept = Arc::<Kept>::default();
        device.read(&kept, "/folder").unwrap();
        for path in ["one", "two"] {
            assert_eq!(device.file(&kept, path).unwrap(), path);
        }
        assert_eq!(device.went_on(), [0, 0, 0]);
        assert!(device.said_who().is_empty());
        assert_eq!(device.seen.lock().unwrap().from_editor, from_editor);
        assert_eq!(kept.held(), 1);
        kept.close();
    }
}

#[test]
fn a_file_on_a_dead_kept_connection_is_read_again_once() {
    let device = Device::supporting(Some(Capabilities::supported()), |connection, nth| {
        match (connection, nth) {
            (0, 1) => Does::Close,
            (1, 1) => Does::Refuse(ProtocolErrorCode::InvalidRequest),
            _ => Does::Answer,
        }
    });
    let kept = Arc::<Kept>::default();
    device.read(&kept, "/folder").unwrap();
    assert_eq!(device.file(&kept, "one").unwrap(), "one");
    assert_eq!(device.went_on(), [0, 0, 1]);
    // The device's own refusal is its answer.
    assert!(device.file(&kept, "missing").is_err());
    assert_eq!(device.went_on(), [0, 0, 1, 1]);
    assert_eq!(kept.held(), 1);
    kept.close();
}

#[test]
fn a_read_on_a_dead_kept_connection_is_made_again_once() {
    for dies in [
        (|connection: usize, nth: usize| match (connection, nth) {
            (0, 1) => Does::Close,
            _ => Does::Answer,
        }) as fn(usize, usize) -> Does,
        |connection: usize, nth: usize| match (connection, nth) {
            (0, 1) => Does::Refuse(ProtocolErrorCode::DaemonShutdownCommitted),
            _ => Does::Answer,
        },
    ] {
        let device = Device::new(dies);
        let kept = Arc::<Kept>::default();
        device.read(&kept, "/before").unwrap();
        let answered = device.read(&kept, "/after").unwrap();
        assert_eq!(answered, answer("/after".as_ref()));
        assert_eq!(device.went_on(), [0, 0, 1]);
        kept.close();
    }

    // The connection made in its place is the last tried.
    let device = Device::new(|connection, nth| match (connection, nth) {
        (0, 0) => Does::Answer,
        _ => Does::Close,
    });
    let kept = Arc::<Kept>::default();
    device.read(&kept, "/before").unwrap();
    assert!(device.read(&kept, "/after").is_err());
    assert_eq!(device.went_on(), [0, 0, 1]);
}

#[test]
fn a_connection_its_daemon_closed_is_not_used_again() {
    let device = Device::new(|connection, _| match connection {
        0 => Does::AnswerAndClose,
        _ => Does::Answer,
    });
    let kept = Arc::<Kept>::default();
    device.read(&kept, "/before").unwrap();
    assert!(device.all_closed());
    device.read(&kept, "/after").unwrap();
    assert_eq!(device.went_on(), [0, 1]);
    kept.close();
}

#[test]
fn a_read_given_up_leaves_nothing_for_the_next() {
    let device = Device::new(|connection, nth| match (connection, nth) {
        (0, 1) => Does::Nothing,
        _ => Does::Answer,
    });
    let kept = Arc::<Kept>::default();
    device.read(&kept, "/before").unwrap();
    let mut reader = device.open(&kept);
    let error = device
        .ask(&mut reader, list("/slow"), Duration::from_millis(100))
        .unwrap_err();
    assert!(matches!(error, ControlError::DeviceReadTimeout), "{error}");
    drop(reader);
    assert_eq!(device.connections(), 1, "its time was up");
    let answered = device.read(&kept, "/next").unwrap();
    assert_eq!(answered, answer("/next".as_ref()));
    assert_eq!(device.went_on(), [0, 0, 1]);
    kept.close();
}

#[test]
fn a_refused_read_leaves_its_connection_usable() {
    let device = Device::new(|_, nth| match nth {
        0 => Does::Refuse(ProtocolErrorCode::InvalidRequest),
        1 => Does::Answer,
        _ => Does::Refuse(ProtocolErrorCode::PermissionDenied),
    });
    let kept = Arc::<Kept>::default();
    assert!(device.read(&kept, "/missing").is_err());
    device.read(&kept, "/there").unwrap();
    assert_eq!(device.connections(), 1);
    assert!(device.read(&kept, "/denied").is_err());
    assert_eq!(kept.held(), 0, "a refused connection isn't kept");
}

#[test]
fn an_idle_connection_is_closed_without_another_read() {
    let device = Device::new(|_, _| Does::Answer);
    let kept = Arc::new(Kept::for_idle(Duration::from_millis(50)));
    device.read(&kept, "/one").unwrap();
    assert!(device.all_closed());
    assert!(eventually(|| !kept.state().closing));
    device.read(&kept, "/two").unwrap();
    assert_eq!(device.connections(), 2);
    assert!(device.all_closed());
}

#[test]
fn what_was_kept_ends_with_its_bridge_or_link() {
    let device = Device::new(|_, _| Does::Answer);
    let kept = Arc::<Kept>::default();
    let ends: [fn(&Kept); 2] = [Kept::renew, Kept::close];
    for end in ends {
        device.read(&kept, "/before").unwrap();
        let mut lent = device.open(&kept);
        drop(device.open(&kept));
        assert_eq!(kept.held(), 1);
        end(&kept);
        assert_eq!(kept.held(), 0);
        // The one in use answers, and isn't kept either.
        device.ask(&mut lent, list("/during"), WAIT).unwrap();
        drop(lent);
        assert_eq!(kept.held(), 0);
        assert!(device.all_closed());
        assert!(eventually(|| !kept.state().closing));
    }
    device.read(&kept, "/closed").unwrap();
    assert_eq!(kept.held(), 0);
}

#[test]
fn a_connection_kept_through_a_sleep_is_not_used() {
    let now = Answered::now().unwrap();
    let answered = |ago: Duration, awake: Duration| Answered {
        since_boot: now.since_boot - ago,
        since: now.since - awake,
    };
    let seconds = Duration::from_secs;
    assert!(answered(seconds(10), seconds(10)).left(IDLE).is_some());
    assert!(answered(seconds(10), seconds(2)).left(IDLE).is_none());
    assert!(answered(IDLE, IDLE).left(IDLE).is_none());

    // The sleep can come before the connection is returned, too.
    let device = Device::new(|_, _| Does::Answer);
    let kept = Arc::<Kept>::default();
    for (slept, held) in [(Duration::ZERO, 1), (seconds(8), 0)] {
        let mut reader = device.open(&kept);
        device.ask(&mut reader, list("/before"), WAIT).unwrap();
        let place = reader.place.as_mut().unwrap();
        place.answered.as_mut().unwrap().since_boot -= slept;
        drop(reader);
        assert_eq!(kept.held(), held);
    }
}

/// Runs `test`, of these, again in a process of its own, as the health it
/// looks at belongs to the process. Returns whether this is that process.
fn in_a_process_of_its_own(test: &str) -> bool {
    const CHILD: &str = "CAGENTS_TEST_KEPT_CONNECTION_HEALTH";
    if std::env::var_os(CHILD).is_some() {
        return true;
    }
    let root = tempfile::Builder::new().prefix("kr-").tempdir().unwrap();
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &format!("device_service::kept::tests::{test}"),
            "--nocapture",
        ])
        .env_clear()
        .env(CHILD, "1")
        .env("CAGENTS_NO_START", "1")
        .env("HOME", root.path())
        .env("XDG_RUNTIME_DIR", root.path())
        .output()
        .unwrap();
    let output = String::from_utf8_lossy(&child.stdout);
    assert!(
        child.status.success() && output.contains("1 passed"),
        "{output}{}",
        String::from_utf8_lossy(&child.stderr)
    );
    false
}

/// A read whose link went silent is made again as soon as the device answers
/// on another, though its own connection was new and still stands.
#[test]
fn a_read_whose_link_is_given_up_is_made_again_once() {
    for file in [false, true] {
        let device =
            Device::supporting(
                Some(Capabilities::supported()),
                |connection, _| match connection {
                    0 => Does::Nothing,
                    _ => Does::Answer,
                },
            );
        let kept = Arc::<Kept>::default();
        thread::scope(|scope| {
            let read = scope.spawn(|| {
                if file {
                    device.file(&kept, "one").unwrap();
                } else {
                    device.read(&kept, "/one").unwrap();
                }
            });
            assert!(eventually(|| device.went_on() == [0]));
            // The other link's end is none of its business.
            kept.give_up(kept.link() + 1);
            assert_eq!(kept.state().waiting.len(), 1);
            assert!(!kept.state().waiting[0].2.is_cancelled());

            kept.give_up(kept.link());
            read.join().unwrap();
        });
        assert_eq!(device.went_on(), [0, 1]);
        assert!(kept.state().waiting.is_empty());
        kept.close();
    }
}

/// Whether the device took a change is unknown until it answers, so nothing
/// may end the wait for that and send it again.
#[test]
fn a_change_whose_link_is_given_up_is_not_sent_again() {
    let device = Device::new(|_, _| Does::Nothing);
    let kept = Arc::<Kept>::default();
    thread::scope(|scope| {
        let change = scope.spawn(|| {
            let mut reader = device.open(&kept);
            device.ask(&mut reader, write(), Duration::from_millis(300))
        });
        assert!(eventually(|| !device.went_on().is_empty()));
        assert!(kept.state().waiting.is_empty(), "nothing can end its wait");
        kept.give_up(kept.link());
        let error = change.join().unwrap().unwrap_err();
        assert!(!error.is_connection_closed(), "{error}");
    });
    assert_eq!(device.went_on().len(), 1);
}

/// Opening a file says how the device is, as every other request does.
#[test]
fn a_file_that_hangs_or_is_lost_says_so_of_the_device() {
    use crate::daemon_health::{self, State};
    if !in_a_process_of_its_own("a_file_that_hangs_or_is_lost_says_so_of_the_device") {
        return;
    }
    let socket = crate::terminal::ipc::daemon_socket_path().unwrap();
    std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
    let device =
        Device::at(
            socket,
            Some(Capabilities::supported()),
            |connection, _| match connection {
                0 => Does::Nothing,
                2 => Does::Close,
                _ => Does::Answer,
            },
        );
    let mut health = daemon_health::subscribe();
    let kept = Arc::<Kept>::default();

    let mut client = device.connect(Carries::Reads).unwrap();
    let hung = client.request_named_prompt(
        editor::Request::Read {
            root: "/checkout".into(),
            path: "one".into(),
        },
        Instant::now() + Duration::from_millis(100),
    );
    assert!(hung.is_err());
    assert!(matches!(
        *health.borrow_and_update(),
        State::Unresponsive { .. }
    ));
    drop(client);
    assert_eq!(device.file(&kept, "two").unwrap(), "two");
    assert!(matches!(*health.borrow_and_update(), State::Responsive));

    kept.close();
    device.file(&kept, "three").unwrap_err();
    assert!(matches!(
        *health.borrow_and_update(),
        State::Unreachable { .. }
    ));
}

/// A person isn't told that the device can't be reached when only a kept
/// connection to it had ended.
#[test]
fn a_dead_kept_connection_says_nothing_about_the_device() {
    use crate::daemon_health::{self, State};
    if !in_a_process_of_its_own("a_dead_kept_connection_says_nothing_about_the_device") {
        return;
    }

    let socket = crate::terminal::ipc::daemon_socket_path().unwrap();
    std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
    let device = Device::at(socket, None, |connection, nth| match (connection, nth) {
        (0, 1) | (1, 1) | (2, _) => Does::Close,
        _ => Does::Answer,
    });
    let mut health = daemon_health::subscribe();
    let kept = Arc::<Kept>::default();
    device.read(&kept, "/before").unwrap();
    device.read(&kept, "/again").unwrap();
    assert_eq!(device.went_on(), [0, 0, 1]);
    assert!(!health.has_changed().unwrap());

    // The new connection ends too: that is news.
    device.read(&kept, "/lost").unwrap_err();
    assert_eq!(device.went_on(), [0, 0, 1, 1, 2]);
    assert!(matches!(
        *health.borrow_and_update(),
        State::Unreachable { .. }
    ));
}

#[test]
fn only_what_changes_nothing_is_a_read() {
    let repository = |request: &RepositoryRequest| {
        Operation::Repository(serde_json::to_string(request).unwrap())
    };
    let worktree = PathBuf::from("/checkout");
    let git = |operation| Operation::Git {
        root: "/checkout".into(),
        operation,
    };
    for read in [
        list("/folder"),
        git(GitOperation::Status),
        repository(&RepositoryRequest::Stashes {
            worktree: worktree.clone(),
        }),
    ] {
        assert!(Read::of(&read).is_some(), "{read:?}");
    }
    for other in [
        write(),
        git(GitOperation::Commit {
            message: "change".into(),
        }),
        repository(&RepositoryRequest::Fetch {
            worktree: worktree.clone(),
            remote: "origin".into(),
        }),
        repository(&RepositoryRequest::SavedDiscards { worktree }),
        Operation::Repository("{\"FromANewerVersion\":{}}".into()),
        Operation::AccountsRead,
    ] {
        assert!(Read::of(&other).is_none(), "{other:?}");
    }
}
