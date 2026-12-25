use super::*;
use crate::{
    project_origins::{History, Origin, Project},
    terminal_ipc::{
        ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ServerEnvelope, ServerMessage,
        ServerResponse, read_frame, write_frame,
    },
};
use std::{os::unix::net::UnixStream, sync::mpsc};

const STUDIO: &str = "5f0c7c1e-9a51-4f4e-8a3c-1b2d3e4f5a6b";

fn studio() -> DeviceId {
    STUDIO.parse().unwrap()
}

fn reply(history: History) -> Reply {
    let project = Project {
        path: "/home/user/app".into(),
        closed: false,
        origin: Origin::Address("https://github.com/acme/app".into()),
        history,
    };
    Reply::new(vec![project], BTreeSet::new()).unwrap()
}

/// A daemon that hands each request to the test, which answers it or ends the
/// connection.
struct Studio {
    requests: mpsc::Sender<(Request, mpsc::Sender<Option<String>>)>,
}

impl Daemon for Studio {
    fn device(&self) -> Option<DeviceId> {
        Some(studio())
    }

    fn origins(&mut self, request: String) -> Result<Option<String>, ControlError> {
        let (answer, answered) = mpsc::channel();
        self.requests
            .send((Request::decode(&request).unwrap(), answer))
            .map_err(|_| ControlError::ConnectionClosed)?;
        match answered.recv() {
            Ok(Some(reply)) => Ok(Some(reply)),
            Ok(None) | Err(_) => Err(ControlError::ConnectionClosed),
        }
    }
}

const SOON: Duration = Duration::from_secs(30);

/// The window asks for a history once it needs one, at once, and is told only
/// what is other than before. After a lost connection the daemon looks at
/// everything again.
#[test]
fn a_held_request_gives_way_to_what_the_window_wants_now() {
    let asking = Asking::default();
    let (told, heard) = async_channel::unbounded();
    let (requests, asked) = mpsc::channel();
    let thread = std::thread::spawn({
        let asking = asking.clone();
        move || {
            ask(&asking, &told, || {
                Ok(Studio {
                    requests: requests.clone(),
                })
            });
        }
    });

    let (first, answer) = asked.recv_timeout(SOON).unwrap();
    assert_eq!(first.seen, None);
    assert!(first.histories.is_empty());
    let unread = reply(History::Unread);
    answer.send(Some(unread.encode().unwrap())).unwrap();
    let first = heard.recv_blocking().unwrap().unwrap();
    assert_eq!((first.device, first.projects.len()), (studio(), 1));
    assert_eq!(first.token, unread.token);

    // Held, until the window wants more: then it isn't a computer that was
    // lost, so what it said still stands.
    let (held, answer) = asked.recv_timeout(SOON).unwrap();
    assert_eq!(held.seen.as_ref(), Some(&unread.token));
    let wanted = BTreeSet::from([PathBuf::from("/home/user/app")]);
    asking.want(wanted.clone());
    drop(answer);
    let (more, answer) = asked.recv_timeout(SOON).unwrap();
    assert_eq!(more.seen, Some(unread.token));
    assert_eq!(more.histories, wanted);
    let known = reply(History::Roots(BTreeSet::from(["1".repeat(40)])));
    answer.send(Some(known.encode().unwrap())).unwrap();
    assert!(heard.recv_blocking().unwrap().is_some());

    // Nothing changed for as long as it was held.
    let (held, answer) = asked.recv_timeout(SOON).unwrap();
    assert_eq!(held.seen.as_ref(), Some(&known.token));
    answer.send(Some(known.encode().unwrap())).unwrap();
    let (held, answer) = asked.recv_timeout(SOON).unwrap();
    assert!(heard.try_recv().is_err());
    assert_eq!(held.seen, Some(known.token));

    drop(answer);
    let (back, answer) = asked.recv_timeout(SOON).unwrap();
    assert_eq!(back.seen, None);
    assert_eq!(back.histories, wanted);

    // What no daemon says is no evidence.
    answer.send(Some("{}".into())).unwrap();
    assert!(heard.recv_blocking().unwrap().is_none());
    drop(heard);
    drop(asked);
    thread.join().unwrap();
}

/// A computer on an older cagents is connected to once, is sent nothing it
/// can't read, and gives no evidence, so its projects are matched with none.
#[test]
fn an_older_computer_is_never_asked_and_joins_nothing() {
    let proof = || crate::model::HostSessionProof {
        host_session_id: crate::model::HostSessionId::new("older-fixture"),
        boot_id: crate::model::BootId::new("older-fixture"),
        host_incarnation: crate::model::HostIncarnation::new("older-fixture"),
    };
    let (client, mut daemon) = UnixStream::pair().unwrap();
    let server = std::thread::spawn(move || {
        daemon.set_read_timeout(Some(SOON)).unwrap();
        let hello: ClientEnvelope = read_frame(&mut daemon).unwrap().unwrap();
        assert!(matches!(hello.request, ClientRequest::Connect { .. }));
        write_frame(
            &mut daemon,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(hello.request_id),
                proof: proof(),
                message: ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: proof(),
                        resumed: Vec::new(),
                    },
                },
            },
        )
        .unwrap();
        read_frame::<ClientEnvelope>(&mut daemon).unwrap().is_none()
    });

    /// The older daemon's connection, on a computer whose ID is known.
    struct Older(ControlClient);
    impl Daemon for Older {
        fn device(&self) -> Option<DeviceId> {
            Some(studio())
        }

        fn origins(&mut self, request: String) -> Result<Option<String>, ControlError> {
            self.0.origins(request)
        }
    }

    let (told, heard) = async_channel::unbounded();
    let connections = Mutex::new(vec![client]);
    // Returns by itself, though the test still listens.
    ask(&Asking::default(), &told, || {
        let connection = connections.lock().unwrap().pop();
        ControlClient::from_stream(connection.expect("it is connected to once")).map(Older)
    });
    assert!(heard.try_recv().unwrap().is_none());
    assert!(server.join().unwrap(), "it was sent nothing more");
}

/// A computer that can't be reached is asked again only after a wait.
#[test]
fn an_unreachable_computer_is_not_asked_over_and_over() {
    let (told, heard) = async_channel::unbounded();
    let attempts = Mutex::new(0);
    std::thread::scope(|scope| {
        let asking = Asking::default();
        // What the window wants meanwhile makes no attempt come sooner.
        asking.want(BTreeSet::from(["/home/user/app".into()]));
        let (attempted, attempt) = mpsc::channel();
        let attempts = &attempts;
        scope.spawn(move || {
            ask(&asking, &told, || {
                *attempts.lock().unwrap() += 1;
                let _ = attempted.send(());
                Err::<ControlClient, _>(ControlError::Connect(
                    std::io::ErrorKind::ConnectionRefused.into(),
                ))
            });
        });
        attempt.recv_timeout(SOON).unwrap();
        drop(heard);
    });
    assert_eq!(attempts.into_inner().unwrap(), 1);
}
