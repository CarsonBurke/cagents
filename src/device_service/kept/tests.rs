use super::*;
use crate::agent_execution::Authority;
use crate::device_service::request_tests::{accepted, proof, reply};
use crate::terminal_ipc::{
    ClientEnvelope, ClientRequest, ProtocolError, ProtocolErrorCode, ServerMessage, ServerResponse,
    read_frame,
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
    authentications: usize,
    /// Each operation, with the connection it came on.
    operations: Vec<(usize, Operation)>,
}

/// A device's daemon that answers each listing with the path asked for.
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
        let directory = tempfile::Builder::new().prefix("kr-").tempdir().unwrap();
        let mut device = Self::at(directory.path().join("daemon.sock"), does);
        device._directory = Some(directory);
        device
    }

    fn at(socket: PathBuf, does: fn(usize, usize) -> Does) -> Self {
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
                    serve(peer.unwrap(), connection, &saw, does);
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

    fn connect(&self) -> Result<ControlClient, ControlError> {
        let mut client = ControlClient::connect(&self.socket)?;
        client.authenticate(Authority::default())?;
        Ok(client)
    }

    fn open(&self, kept: &Arc<Kept>) -> Reader {
        Reader::open(Some(kept.clone()), || self.connect()).unwrap()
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
            || self.connect(),
            |error| error,
        )
    }

    fn read(&self, kept: &Arc<Kept>, path: &str) -> Result<Reply, ControlError> {
        self.ask(&mut self.open(kept), list(path), WAIT)
    }

    fn connections(&self) -> usize {
        self.seen.lock().unwrap().connections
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
    seen: &Mutex<Seen>,
    does: fn(usize, usize) -> Does,
) {
    let mut nth = 0;
    while let Ok(Some(request)) = read_frame::<ClientEnvelope>(&mut peer) {
        let operation = match &request.request {
            ClientRequest::Connect { .. } => {
                let response = ServerResponse::Connected {
                    proof: proof(),
                    resumed: vec![],
                };
                reply(&mut peer, &request, ServerMessage::Response { response });
                continue;
            }
            ClientRequest::Authenticate { .. } => {
                seen.lock().unwrap().authentications += 1;
                accepted(&mut peer, &request);
                continue;
            }
            ClientRequest::DeviceOperation { operation } => operation.clone(),
            _ => panic!("only device operations are sent here"),
        };
        let answer = ServerMessage::Response {
            response: ServerResponse::DeviceOperation {
                reply: match &operation {
                    Operation::List { path } => answer(path),
                    _ => Reply::Saved,
                },
            },
        };
        seen.lock()
            .unwrap()
            .operations
            .push((connection, operation));
        let does = does(connection, nth);
        nth += 1;
        match does {
            Does::Answer => reply(&mut peer, &request, answer),
            Does::AnswerAndClose => {
                reply(&mut peer, &request, answer);
                return;
            }
            Does::Close => return,
            Does::Nothing => {}
            Does::Refuse(code) => reply(
                &mut peer,
                &request,
                ServerMessage::Error(ProtocolError::new(code, "refused", false)),
            ),
        }
    }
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
fn reads_in_turn_share_one_connection_and_its_authentication() {
    let device = Device::new(|_, _| Does::Answer);
    let kept = Arc::<Kept>::default();
    for path in ["/one", "/two", "/three"] {
        assert_eq!(device.read(&kept, path).unwrap(), answer(path.as_ref()));
    }
    assert_eq!(device.connections(), 1);
    assert_eq!(device.seen.lock().unwrap().authentications, 1);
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
    assert_eq!(kept.held(), 0, "a change's connection isn't kept");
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

/// A person isn't told that the device can't be reached when only a kept
/// connection to it had ended.
#[test]
fn a_dead_kept_connection_says_nothing_about_the_device() {
    use crate::daemon_health::{self, State};
    const CHILD: &str = "CAGENTS_TEST_DEAD_KEPT_CONNECTION";

    // The health belongs to the process, so this has one of its own.
    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::Builder::new().prefix("kr-").tempdir().unwrap();
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "device_service::kept::tests::a_dead_kept_connection_says_nothing_about_the_device",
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
        return;
    }

    let socket = crate::terminal::ipc::daemon_socket_path().unwrap();
    std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
    let device = Device::at(socket, |connection, nth| match (connection, nth) {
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
