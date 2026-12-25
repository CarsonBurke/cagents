use super::{Operation, Reply, request_as};
use crate::{
    agent_execution::Authority,
    model::{BootId, HostIncarnation, HostSessionId, HostSessionProof},
    terminal_ipc::{
        ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ProtocolError, ProtocolErrorCode,
        ServerEnvelope, ServerMessage, ServerResponse, read_frame, write_frame,
    },
};
use std::{
    cell::{Cell, RefCell},
    io,
    os::unix::net::{UnixListener, UnixStream},
    path::PathBuf,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

pub(crate) fn proof() -> HostSessionProof {
    HostSessionProof {
        host_session_id: HostSessionId::new("device-request-fixture"),
        boot_id: BootId::new("fixture-boot"),
        host_incarnation: HostIncarnation::new("fixture-incarnation"),
    }
}

pub(crate) fn reply(peer: &mut UnixStream, request: &ClientEnvelope, message: ServerMessage) {
    write_frame(
        peer,
        &ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(request.request_id),
            proof: proof(),
            message,
        },
    )
    .unwrap();
}

pub(super) fn accepted(peer: &mut UnixStream, request: &ClientEnvelope) {
    reply(
        peer,
        request,
        ServerMessage::Response {
            response: ServerResponse::Accepted,
        },
    );
}

fn authenticate(peer: &mut UnixStream, expected: &Authority) -> ClientEnvelope {
    let auth: ClientEnvelope = read_frame(peer).unwrap().unwrap();
    assert_eq!(auth.proof, Some(proof()));
    assert!(
        matches!(&auth.request, ClientRequest::Authenticate { authority } if authority == expected),
        "authentication must precede the device operation"
    );
    auth
}

fn denied() -> ServerMessage {
    ServerMessage::Error(ProtocolError::new(
        ProtocolErrorCode::PermissionDenied,
        "The fixture refused this scope",
        false,
    ))
}

fn home() -> Reply {
    Reply::Home {
        path: "/selected-device/home".into(),
        shell: "/bin/sh".into(),
        environment: Default::default(),
    }
}

/// A private framed peer, never a daemon/provider or global runtime socket.
/// The listener and every stream read are bounded even if a regression sends
/// nothing. Returning the listener lets the caller check for another connection
/// after the production helper has returned, not at an earlier race-prone cut.
fn server(
    serve: impl FnOnce(&mut UnixStream) + Send + 'static,
) -> (tempfile::TempDir, PathBuf, JoinHandle<UnixListener>) {
    server_with_handshake(
        ServerMessage::Response {
            response: ServerResponse::Connected {
                proof: proof(),
                resumed: vec![],
            },
        },
        serve,
    )
}

fn server_with_handshake(
    handshake: impl Into<Option<ServerMessage>>,
    serve: impl FnOnce(&mut UnixStream) + Send + 'static,
) -> (tempfile::TempDir, PathBuf, JoinHandle<UnixListener>) {
    let handshake = handshake.into();
    server_after_hello(move |peer, hello| {
        if let Some(handshake) = handshake {
            reply(peer, &hello, handshake);
        }
        serve(peer);
    })
}

fn server_after_hello(
    serve: impl FnOnce(&mut UnixStream, ClientEnvelope) + Send + 'static,
) -> (tempfile::TempDir, PathBuf, JoinHandle<UnixListener>) {
    let directory = tempfile::Builder::new().prefix("dv-").tempdir().unwrap();
    let socket = directory.path().join("selected.sock");
    let listener = crate::descriptor::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let worker = thread::spawn(move || {
        let mut peer = connected(&listener);
        let hello: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
        assert!(matches!(&hello.request, ClientRequest::Connect { .. }));
        serve(&mut peer, hello);
        assert!(
            read_frame::<ClientEnvelope>(&mut peer).unwrap().is_none(),
            "no additional device request or User authentication after the result"
        );
        listener
    });
    (directory, socket, worker)
}

/// The next connection to a nonblocking `listener`.
fn connected(listener: &UnixListener) -> UnixStream {
    let deadline = Instant::now() + Duration::from_secs(3);
    let peer = loop {
        match crate::descriptor::accept(listener) {
            Ok((peer, _)) => break peer,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "selected peer was not connected");
                thread::sleep(Duration::from_millis(2));
            }
            Err(error) => panic!("private listener: {error}"),
        }
    };
    peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    peer.set_write_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    peer
}

fn finished(worker: JoinHandle<UnixListener>) {
    let listener = worker.join().unwrap();
    assert!(
        matches!(crate::descriptor::accept(&listener), Err(error) if error.kind() == io::ErrorKind::WouldBlock),
        "the helper must not open a retry connection"
    );
}

fn successful_user(peer: &mut UnixStream) {
    let auth = authenticate(peer, &Authority::default());
    accepted(peer, &auth);
    let operation: ClientEnvelope = read_frame(peer).unwrap().unwrap();
    assert_eq!(operation.proof, Some(proof()));
    assert!(matches!(
        &operation.request,
        ClientRequest::DeviceOperation {
            operation: Operation::Home
        }
    ));
    reply(
        peer,
        &operation,
        ServerMessage::Response {
            response: ServerResponse::DeviceOperation { reply: home() },
        },
    );
}

#[cfg(feature = "ui")]
#[test]
fn a_definite_device_save_refusal_cannot_become_a_verification_candidate() {
    use crate::control::ControlError;

    for (code, unknown) in [
        (ProtocolErrorCode::DaemonShutdownCommitted, false),
        (ProtocolErrorCode::TerminalUnavailable, false),
        (ProtocolErrorCode::InvalidRequest, false),
        (ProtocolErrorCode::Internal, true),
    ] {
        let failure = super::editor_save_failure(ControlError::Remote {
            code,
            message: "the device editor refused the request".into(),
            retryable: false,
        });
        assert_eq!(failure.outcome_unknown, unknown, "{code:?}");
    }
    assert!(super::editor_save_failure(ControlError::ConnectionClosed).outcome_unknown);
}

/// Only a save the device gave no answer to goes again by itself once it is
/// back: not one it refused, nor one another computer would get.
#[cfg(feature = "ui")]
#[test]
fn a_save_is_lost_only_without_an_answer() {
    use super::image_upload::{SendError, Unopened};
    use crate::{control::ControlError, terminal::ipc::FrameError};
    use std::io::ErrorKind;

    let timeout = || ControlError::ReplyTimeout {
        timeout: std::time::Duration::from_secs(1),
        error: FrameError::Io(ErrorKind::TimedOut.into()),
    };
    for error in [
        ControlError::Connect(ErrorKind::ConnectionRefused.into()),
        ControlError::ConnectionClosed,
        ControlError::NotSent(Box::new(ControlError::ConnectionClosed)),
        timeout(),
    ] {
        let said = error.to_string();
        assert!(super::write_failure(error).reason.lost, "{said}");
    }
    for error in [
        ControlError::Remote {
            code: ProtocolErrorCode::Internal,
            message: "the disk is full".into(),
            retryable: true,
        },
        ControlError::DeviceAccess("not allowed".into()),
        ControlError::DeviceIdentity(crate::device::IdentityError::Unowned),
        ControlError::UnsupportedVersion { actual: 1 },
    ] {
        let said = error.to_string();
        assert!(!super::write_failure(error).reason.lost, "{said}");
    }

    // A file that isn't text goes over a connection of its own.
    let opening = |error: Unopened| {
        error.message("desktop", |failure, _| {
            SendError::Failed(format!("{failure:?}"))
        })
    };
    for error in [
        ControlError::Connect(ErrorKind::ConnectionRefused.into()),
        ControlError::ConnectionClosed,
        timeout(),
    ] {
        let said = error.to_string();
        assert!(
            matches!(opening(error.into()), SendError::Lost(_)),
            "{said}"
        );
    }
    for error in [
        ControlError::DeviceIdentity(crate::device::IdentityError::Unowned).into(),
        ControlError::UnsupportedVersion { actual: 1 }.into(),
        Unopened::from("The background service is still stopping".to_owned()),
    ] {
        assert!(matches!(opening(error), SendError::Failed(_)));
    }
}

#[test]
fn user_request_keeps_readiness_and_authenticates_before_one_device_operation() {
    let (_directory, socket, worker) = server(successful_user);
    let starts = Cell::new(0);
    assert_eq!(
        request_as(
            Operation::Home,
            Authority::default(),
            false,
            || panic!("ordinary User retains the existing readiness/start path"),
            // Readiness hands over the connection its handshake proved;
            // `finished` shows the request needed no other (#3127).
            || {
                starts.set(starts.get() + 1);
                crate::control::ControlClient::connect(&socket)
                    .map_err(|error| error.to_string().into())
            },
        )
        .unwrap(),
        home()
    );
    assert_eq!(starts.get(), 1);
    finished(worker);
}

#[cfg(feature = "ui")]
#[test]
fn a_history_check_stops_waiting_for_the_device_handshake_at_its_deadline() {
    use super::{ReadConnection, ReadFailure};

    let (_directory, socket, worker) = server_with_handshake(None::<ServerMessage>, |_| {});
    let failure = ReadConnection::open_socket_until(
        &socket,
        Authority::default(),
        PROTOCOL_VERSION,
        |_| panic!("the private peer did not respond"),
        Instant::now() + Duration::from_secs(1),
    )
    .err()
    .expect("the handshake must use the history deadline");
    assert_eq!(
        failure,
        ReadFailure::Failed("the device did not answer before the read deadline".into())
    );
    finished(worker);
}

#[cfg(feature = "ui")]
#[test]
fn a_history_check_stops_waiting_for_device_authentication_at_its_deadline() {
    use super::{ReadConnection, ReadFailure};

    let (_directory, socket, worker) = server(|peer| {
        let _ = authenticate(peer, &Authority::default());
        // Keep this exact connection open without acknowledging authentication.
    });
    let failure = ReadConnection::open_socket_until(
        &socket,
        Authority::default(),
        PROTOCOL_VERSION,
        |_| panic!("the private peer supports the history read"),
        Instant::now() + Duration::from_secs(1),
    )
    .err()
    .expect("authentication must use the history deadline");
    assert_eq!(
        failure,
        ReadFailure::Failed("the device did not answer before the read deadline".into())
    );
    finished(worker);
}

#[cfg(feature = "ui")]
#[test]
fn later_history_requests_use_the_deadline_of_the_same_connection() {
    use super::{ReadConnection, ReadFailure};

    let (_directory, socket, worker) = server(|peer| {
        let auth = authenticate(peer, &Authority::default());
        accepted(peer, &auth);
        let first: ClientEnvelope = read_frame(peer).unwrap().unwrap();
        assert!(matches!(
            &first.request,
            ClientRequest::DeviceOperation { operation: Operation::ConversationHistory(value) }
                if value == "first batch"
        ));
        reply(
            peer,
            &first,
            ServerMessage::Response {
                response: ServerResponse::DeviceOperation {
                    reply: Reply::ConversationHistory("first reply".into()),
                },
            },
        );
        let second: ClientEnvelope = read_frame(peer).unwrap().unwrap();
        assert!(matches!(
            second.request,
            ClientRequest::DeviceOperation { operation: Operation::ConversationHistory(value) }
                if value == "second batch"
        ));
        // Keep this exact connection open without responding to the second read.
    });
    let mut read = ReadConnection::open_socket_until(
        &socket,
        Authority::default(),
        PROTOCOL_VERSION,
        |_| panic!("the private peer supports the history read"),
        Instant::now() + Duration::from_secs(1),
    )
    .unwrap();
    assert_eq!(
        read.request(Operation::ConversationHistory("first batch".into()))
            .unwrap(),
        Reply::ConversationHistory("first reply".into())
    );
    assert_eq!(
        read.request(Operation::ConversationHistory("second batch".into()))
            .unwrap_err(),
        ReadFailure::Failed("the device did not answer before the read deadline".into())
    );
    drop(read);
    finished(worker);
}

/// A device reads a whole file before it sends the first part. Cancelling
/// closes the connection that waits for it at once: the peer sees it close.
#[cfg(feature = "ui")]
#[test]
fn a_cancelled_file_copy_hangs_up_while_the_device_reads_the_file() {
    use super::{ReadConnection, file_download};

    let cancel = crate::process::CancellationToken::new();
    let asked = cancel.clone();
    let (directory, socket, worker) = server(move |peer| {
        let auth = authenticate(peer, &Authority::default());
        accepted(peer, &auth);
        let first: ClientEnvelope = read_frame(peer).unwrap().unwrap();
        assert!(matches!(
            &first.request,
            ClientRequest::DeviceOperation { operation: Operation::ReadFilePart(part) }
                if part.offset == 0
        ));
        // Keep this connection open without answering the first part.
        asked.cancel();
    });
    let (mut client, _hang_up) =
        crate::control::ControlClient::connect_unless(&socket, &cancel).unwrap();
    client.authenticate(Authority::default()).unwrap();
    let connection = ReadConnection::made(client, None);
    let cache = directory.path().join("cache");
    file_download::fetch_over(
        connection,
        &cache,
        "/".as_ref(),
        "/device/video.mkv".as_ref(),
        |_, _| panic!("no part arrived"),
    )
    .unwrap_err();
    finished(worker);
}

/// Cancelling ends whatever a copy, the look at the device's file after it, or
/// the check of what deleting a worktree would lose waits for: a device that
/// doesn't greet as much as one that doesn't answer. The device isn't taken for
/// one that went away. Runs in a process of its own, whose daemon socket is
/// this test's.
#[cfg(feature = "ui")]
#[test]
fn a_cancelled_copy_look_or_check_ends_before_and_after_the_device_greets() {
    use super::{
        file_download, request_observed_unless, request_worktree_deletion_unless,
        request_worktree_removal_check,
    };
    use crate::{
        daemon_health,
        process::CancellationToken,
        terminal_ipc::{
            FrameCodec, MAX_FRAME_BYTES,
            capabilities::{Capabilities, Capability},
            named::Frame,
        },
    };
    const CHILD: &str = "CAGENTS_TEST_CANCELLED_DEVICE_READ";

    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::Builder::new().prefix("dv-").tempdir().unwrap();
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "device_service::request_tests::a_cancelled_copy_look_or_check_ends_before_and_after_the_device_greets",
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
    let listener = crate::descriptor::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let copy = |cancel: &CancellationToken| {
        let path = "/device/video.mkv".as_ref();
        file_download::fetch("/".as_ref(), path, cancel, |_, _| {}).is_err()
    };
    let look = |cancel: &CancellationToken| {
        request_observed_unless("/device".as_ref(), "video.mkv".as_ref(), cancel).is_err()
    };
    let check = |cancel: &CancellationToken| {
        let request = crate::worktree_deletion::Request::Review {
            repository: "/device/.git".into(),
            path: "/device/.worktrees/feature".into(),
        };
        request_worktree_deletion_unless(request, cancel).is_err()
    };
    let older_check = |cancel: &CancellationToken| {
        request_worktree_removal_check("/device".into(), "feature".into(), cancel).is_err()
    };
    let none = Capabilities::default();
    let reads: [(&str, Capabilities, &dyn Fn(&CancellationToken) -> bool); 4] = [
        ("copy", none, &copy),
        ("look", none, &look),
        (
            "check",
            Capabilities::only(Capability::WorktreeDeletion),
            &check,
        ),
        ("older check", none, &older_check),
    ];
    for (name, capabilities, read) in reads {
        for greets in [false, true] {
            let cancel = CancellationToken::new();
            thread::scope(|scope| {
                scope.spawn(|| {
                    let mut peer = connected(&listener);
                    let hello: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
                    if greets {
                        let welcome = ServerEnvelope {
                            version: PROTOCOL_VERSION,
                            request_id: Some(hello.request_id),
                            proof: proof(),
                            message: ServerMessage::Response {
                                response: ServerResponse::Connected {
                                    proof: proof(),
                                    resumed: vec![],
                                },
                            },
                        };
                        write_frame(&mut peer, &capabilities.with_frame(welcome)).unwrap();
                        let auth = authenticate(&mut peer, &Authority::default());
                        accepted(&mut peer, &auth);
                        let asked = FrameCodec::new(MAX_FRAME_BYTES)
                            .read_decoding(&mut peer, Frame::<ClientEnvelope>::decode)
                            .unwrap()
                            .unwrap();
                        match asked {
                            Frame::Baseline(asked) => assert!(matches!(
                                asked.request,
                                ClientRequest::DeviceOperation { .. }
                            )),
                            Frame::Named(asked) => {
                                assert_eq!(asked.capability(), Some(Capability::WorktreeDeletion));
                            }
                        }
                    }
                    cancel.cancel();
                    assert!(
                        read_frame::<ClientEnvelope>(&mut peer).unwrap().is_none(),
                        "{name}: the connection closes"
                    );
                });
                assert!(read(&cancel), "{name}");
            });
            assert_eq!(
                daemon_health::current(),
                daemon_health::State::Responsive,
                "{name}: giving up is no outage"
            );
        }
    }
}

#[cfg(feature = "ui")]
fn mention_file_request() -> String {
    serde_json::to_string(&crate::repository::RepositoryRequest::MentionFiles {
        worktree: PathBuf::from("/private/checkout"),
        previous: None,
    })
    .unwrap()
}

#[cfg(feature = "ui")]
#[test]
fn a_device_mention_with_an_expired_budget_does_not_connect() {
    use crate::control::ControlError;

    let directory = tempfile::Builder::new()
        .prefix("dv-expired-")
        .tempdir()
        .unwrap();
    let socket = directory.path().join("selected.sock");
    let listener = crate::descriptor::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();

    assert!(matches!(
        super::request_read_on_socket_until(
            None,
            &socket,
            Authority::default(),
            Operation::Repository(mention_file_request()),
            Instant::now(),
        ),
        Err(ControlError::DeviceReadTimeout),
    ));
    assert!(
        matches!(crate::descriptor::accept(&listener), Err(error) if error.kind() == io::ErrorKind::WouldBlock),
        "an expired request must return before opening a connection",
    );
}

#[cfg(feature = "ui")]
#[test]
fn an_authenticated_device_mention_does_not_send_after_its_deadline() {
    use crate::control::ControlError;

    let (_directory, socket, worker) = server(|peer| {
        let auth = authenticate(peer, &Authority::default());
        accepted(peer, &auth);
        // The fixture requires EOF here, with no device operation frame.
    });
    let setup_deadline = Instant::now() + Duration::from_secs(3);
    let mut client = super::connect_read_socket_until(&socket, setup_deadline).unwrap();
    client
        .authenticate_for_device_read(Authority::default(), setup_deadline)
        .unwrap();

    assert!(matches!(
        client.device_read_until(
            Operation::Repository(mention_file_request()),
            Instant::now()
        ),
        Err(ControlError::DeviceReadTimeout),
    ));
    drop(client);
    finished(worker);
}

#[cfg(feature = "ui")]
#[test]
fn a_device_mention_retires_the_connection_when_its_read_deadline_expires() {
    use crate::control::ControlError;

    let request = mention_file_request();
    let expected = request.clone();
    let (_directory, socket, worker) = server_after_hello(move |peer, hello| {
        // Let the handshake spend part of this read's budget. The listing
        // remains unanswered until the client's own deadline closes the stream.
        thread::sleep(Duration::from_millis(250));
        reply(
            peer,
            &hello,
            ServerMessage::Response {
                response: ServerResponse::Connected {
                    proof: proof(),
                    resumed: vec![],
                },
            },
        );
        let auth = authenticate(peer, &Authority::default());
        accepted(peer, &auth);
        let operation: ClientEnvelope = read_frame(peer).unwrap().unwrap();
        assert_eq!(operation.proof, Some(proof()));
        assert!(matches!(
            operation.request,
            ClientRequest::DeviceOperation { operation: Operation::Repository(encoded) }
                if encoded == expected
        ));
    });

    let deadline = Instant::now() + Duration::from_secs(1);
    assert!(matches!(
        super::request_read_on_socket_until(
            None,
            &socket,
            Authority::default(),
            Operation::Repository(request),
            deadline,
        ),
        Err(ControlError::DeviceReadTimeout),
    ));
    finished(worker);
}

#[test]
fn explicit_no_start_user_request_uses_the_selected_socket_without_readiness() {
    let (_directory, socket, worker) = server(successful_user);
    let selections = Cell::new(0);
    assert_eq!(
        request_as(
            Operation::Home,
            Authority::default(),
            true,
            || {
                selections.set(selections.get() + 1);
                Ok(socket)
            },
            || panic!("explicit no-start must never enter daemon readiness"),
        )
        .unwrap(),
        home()
    );
    assert_eq!(selections.get(), 1);
    finished(worker);
}

#[test]
fn scoped_request_keeps_captured_authority_through_selection_and_device_refusal() {
    let authority = Authority::session("fixture-captured-device-capability".into());
    let expected = authority.clone();
    let (_directory, socket, worker) = server(move |peer| {
        let auth = authenticate(peer, &expected);
        accepted(peer, &auth);
        let operation: ClientEnvelope = read_frame(peer).unwrap().unwrap();
        assert_eq!(operation.proof, Some(proof()));
        assert!(matches!(
            &operation.request,
            ClientRequest::DeviceOperation {
                operation: Operation::Home
            }
        ));
        reply(peer, &operation, denied());
    });
    // Model a different later environment sample without changing process
    // environment: the authority passed to the real helper is already captured.
    let later_sample = RefCell::new(authority.clone());
    let captured = later_sample.borrow().clone();
    let error = request_as(
        Operation::Home,
        captured,
        false,
        || {
            *later_sample.borrow_mut() = Authority::default();
            Ok(socket)
        },
        || panic!("a scoped request must never start a daemon"),
    )
    .unwrap_err();
    assert_eq!(error, "The fixture refused this scope");
    assert!(!error.contains(authority.token().unwrap()));
    finished(worker);
}

#[test]
fn a_refusal_shown_to_its_reader_is_the_daemons_own_wording() {
    let (_directory, socket, worker) = server(move |peer| {
        let auth = authenticate(peer, &Authority::default());
        accepted(peer, &auth);
        let operation: ClientEnvelope = read_frame(peer).unwrap().unwrap();
        reply(peer, &operation, denied());
    });
    let error = super::request_described(
        Operation::Home,
        Authority::default(),
        true,
        || Ok(socket),
        || panic!("no daemon is started"),
        super::reader_message,
    )
    .unwrap_err();
    assert_eq!(error, "The fixture refused this scope");
    finished(worker);
}

/// Only the daemon's own busy refusal leaves the caller free to say nothing
/// was done; any other refusal stays a failure in its own words.
#[test]
fn only_the_daemons_busy_refusal_reads_as_busy() {
    for (refusal, expected) in [
        (
            ServerMessage::Error(ProtocolError::new(
                ProtocolErrorCode::DaemonBusy,
                crate::terminal_ipc::DAEMON_BUSY,
                true,
            )),
            crate::control::RequestError::Refused(crate::control::Refusal::Busy),
        ),
        (
            denied(),
            crate::control::RequestError::Failed("The fixture refused this scope".into()),
        ),
    ] {
        let (_directory, socket, worker) = server(move |peer| {
            let auth = authenticate(peer, &Authority::default());
            accepted(peer, &auth);
            let operation: ClientEnvelope = read_frame(peer).unwrap().unwrap();
            reply(peer, &operation, refusal);
        });
        let error = super::request_described(
            Operation::Home,
            Authority::default(),
            true,
            || Ok(socket),
            || panic!("no daemon is started"),
            crate::control::RequestError::from,
        )
        .unwrap_err();
        assert_eq!(error, expected);
        finished(worker);
    }
}

#[test]
fn refused_present_authority_never_dispatches_or_falls_back_to_user() {
    for authority in [
        Authority::session("fixture-invalid-device-capability".into()),
        // from_environment preserves an empty credential for non-Unicode
        // presence too; exercise that representation without env mutation.
        Authority::session(String::new()),
    ] {
        let expected = authority.clone();
        let (_directory, socket, worker) = server(move |peer| {
            let auth = authenticate(peer, &expected);
            reply(peer, &auth, denied());
        });
        let error = request_as(
            Operation::Home,
            authority.clone(),
            false,
            || Ok(socket),
            || panic!("even invalid presence must not become User startup"),
        )
        .unwrap_err();
        assert_eq!(error, "The fixture refused this scope");
        if let Some(token) = authority.token().filter(|token| !token.is_empty()) {
            assert!(!error.contains(token));
            assert!(!format!("{authority:?}").contains(token));
        }
        finished(worker);
    }
}

#[test]
fn scoped_and_no_start_requests_preserve_selected_socket_errors_without_startup() {
    for (authority, no_start) in [
        (Authority::session("fixture-selected-scope".into()), false),
        (Authority::session(String::new()), false),
        (Authority::default(), true),
    ] {
        let selections = Cell::new(0);
        let result = request_as(
            Operation::Home,
            authority,
            no_start,
            || {
                selections.set(selections.get() + 1);
                Err("selected device unavailable".into())
            },
            || panic!("a selected-socket error must not fall back to startup"),
        );
        assert_eq!(result, Err("selected device unavailable".into()));
        assert_eq!(selections.get(), 1);
    }
    let starts = Cell::new(0);
    assert_eq!(
        request_as(
            Operation::Home,
            Authority::default(),
            false,
            || panic!("ordinary User uses readiness, not a selected-only fallback"),
            || {
                starts.set(starts.get() + 1);
                Err("User daemon readiness failed".to_owned().into())
            },
        ),
        Err("User daemon readiness failed".into())
    );
    assert_eq!(starts.get(), 1);
}

#[test]
fn handshake_refusal_and_proof_mismatch_never_authenticate_dispatch_or_retry() {
    let mut other_proof = proof();
    other_proof.host_incarnation = HostIncarnation::new("other-fixture-incarnation");
    for (authority, no_start, handshake, expected_error) in [
        (
            Authority::session("fixture-handshake-scope".into()),
            false,
            denied(),
            "The fixture refused this scope",
        ),
        (
            Authority::default(),
            true,
            ServerMessage::Response {
                response: ServerResponse::Connected {
                    proof: other_proof,
                    resumed: vec![],
                },
            },
            "proof does not match",
        ),
    ] {
        let (_directory, socket, worker) = server_with_handshake(handshake, |_| {});
        let selections = Cell::new(0);
        let error = request_as(
            Operation::Home,
            authority,
            no_start,
            || {
                selections.set(selections.get() + 1);
                Ok(socket)
            },
            || panic!("a failed selected handshake must not trigger startup"),
        )
        .unwrap_err();
        assert!(error.contains(expected_error), "{error}");
        assert_eq!(selections.get(), 1);
        finished(worker);
    }
}

#[test]
fn missing_selected_socket_never_starts_or_retries_as_user() {
    let directory = tempfile::Builder::new().prefix("dv-").tempdir().unwrap();
    for (authority, no_start) in [
        (Authority::session("fixture-missing-scope".into()), false),
        (Authority::session(String::new()), false),
        (Authority::default(), true),
    ] {
        let selections = Cell::new(0);
        let error = request_as(
            Operation::Home,
            authority,
            no_start,
            || {
                selections.set(selections.get() + 1);
                Ok(directory.path().join("missing.sock"))
            },
            || panic!("a missing selected daemon must not trigger startup"),
        )
        .unwrap_err();
        assert!(error.starts_with("could not connect to the daemon:"));
        assert_eq!(selections.get(), 1);
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    }
}

/// A device daemon of another protocol answers the handshake in its own
/// envelope version. Both ways of reaching it keep that number, so the
/// person is told which side to update rather than a generic failure.
#[test]
fn a_device_daemon_of_another_protocol_is_reported_as_incompatible() {
    for (no_start, actual) in [(true, PROTOCOL_VERSION - 1), (false, PROTOCOL_VERSION + 1)] {
        let directory = tempfile::Builder::new().prefix("dv-").tempdir().unwrap();
        let socket = directory.path().join("selected.sock");
        let listener = crate::descriptor::bind(&socket).unwrap();
        let worker = thread::spawn(move || {
            let (mut peer, _) = listener.accept().unwrap();
            let hello: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
            write_frame(
                &mut peer,
                &ServerEnvelope {
                    version: actual,
                    request_id: Some(hello.request_id),
                    proof: proof(),
                    message: ServerMessage::Error(ProtocolError::new(
                        ProtocolErrorCode::UnsupportedVersion,
                        "protocol version is unsupported",
                        false,
                    )),
                },
            )
            .unwrap();
        });
        let connect = socket.clone();
        let failure = super::request_described(
            Operation::Home,
            Authority::default(),
            no_start,
            || Ok(socket),
            || match crate::control::ControlClient::connect(&connect) {
                Err(error @ crate::control::ControlError::UnsupportedVersion { .. }) => {
                    Err(super::ReadyError::Control(error))
                }
                result => result.map_err(|error| error.to_string().into()),
            },
            super::refusable,
        )
        .unwrap_err();
        assert!(
            matches!(failure, super::Failure::Incompatible(version) if version == actual),
            "{failure:?}"
        );
        worker.join().unwrap();
    }
}

#[test]
fn only_a_devices_daemon_refusal_is_retyped() {
    use super::{ReadyError, ready_error};
    use crate::terminal::HostedTerminalStartError;
    let refusal = || HostedTerminalStartError::HostIncompatible { actual: 1 };
    assert!(matches!(
        ready_error(refusal(), true),
        ReadyError::Control(crate::control::ControlError::UnsupportedVersion { actual: 1 })
    ));
    // This computer's own daemon keeps the guidance to rebuild it.
    let ReadyError::Other(local) = ready_error(refusal(), false) else {
        panic!("a local refusal was retyped");
    };
    assert_eq!(local, refusal().to_string());
}

#[test]
fn ready_client_keeps_connection_errors_typed() {
    use super::{ReadyError, ready_error};
    use crate::{control::ControlError, terminal::HostedTerminalStartError};

    let reset = HostedTerminalStartError::Connect(ControlError::Frame(
        crate::terminal_ipc::FrameError::Io(io::ErrorKind::ConnectionReset.into()),
    ));
    let ReadyError::Control(ControlError::Frame(crate::terminal_ipc::FrameError::Io(lost))) =
        ready_error(reset, true)
    else {
        panic!("a device handshake lost its transport error");
    };
    assert_eq!(lost.kind(), io::ErrorKind::ConnectionReset);
}

/// A device's service that is stopping, was replaced by a version this
/// computer can't talk to, or never answers has said nothing about what was
/// asked, unlike one that refuses it. The words stay the service's own, and
/// every other reader still sees them as a plain failure.
#[cfg(feature = "ui")]
#[test]
fn a_read_tells_a_service_that_answered_nothing_from_one_that_refused() {
    use super::ReadFailure;
    use crate::{
        control::ControlError,
        terminal_ipc::{DAEMON_STOPPING, DAEMON_TAKING_OVER, FrameError},
    };

    let remote = |code, message: &str| ControlError::Remote {
        code,
        message: message.into(),
        retryable: true,
    };
    let unavailable = ProtocolErrorCode::TerminalUnavailable;
    let failures: [(fn() -> ControlError, bool); 2] = [
        (|| ControlError::UnsupportedVersion { actual: 1 }, false),
        (
            || ControlError::ReplyTimeout {
                timeout: Duration::from_secs(120),
                error: FrameError::Io(io::ErrorKind::TimedOut.into()),
            },
            true,
        ),
    ];
    for (error, timed_out) in failures {
        let message = error().to_string();
        assert_eq!(
            super::request_read_failure_from(Some("amd"), || None, error()),
            ReadFailure::Unserved {
                message: message.clone(),
                timed_out,
            }
        );
        for other in [
            // This computer's own service, and the readers of a listing.
            super::request_read_failure_from(None, || None, error()),
            super::read_failure_from(Some("amd"), || None, error()),
        ] {
            assert_eq!(other, ReadFailure::Failed(message.clone()));
        }
    }
    for (code, message) in [
        (unavailable, DAEMON_STOPPING),
        (unavailable, DAEMON_TAKING_OVER),
        (ProtocolErrorCode::DaemonShutdownCommitted, "Stopping"),
    ] {
        assert_eq!(
            super::request_read_failure_from(Some("amd"), || None, remote(code, message)),
            ReadFailure::Unserved {
                message: message.into(),
                timed_out: false,
            }
        );
    }
    let refused = "Project directory is unavailable";
    assert_eq!(
        super::request_read_failure_from(Some("amd"), || None, remote(unavailable, refused)),
        ReadFailure::Failed(refused.into())
    );
    assert!(
        matches!(
            super::request_read_failure_from(Some("amd"), || None, ControlError::ConnectionClosed),
            ReadFailure::Disconnected { .. }
        ),
        "a lost connection is still said as one"
    );
}

/// A device bridge that cannot forward a connection drops it with the
/// client's Connect unread, which the client reads as a reset. That is a lost
/// connection, said as such, rather than the device's answer; this
/// computer's own daemon keeps the transport's words.
#[cfg(all(feature = "ui", target_os = "linux"))]
#[test]
fn a_bridge_dropping_the_connection_unread_is_a_lost_device_connection() {
    for device in [Some("amd"), None] {
        let directory = tempfile::Builder::new().prefix("dv-").tempdir().unwrap();
        let socket = directory.path().join("selected.sock");
        let listener = crate::descriptor::bind(&socket).unwrap();
        let dropper = thread::spawn(move || {
            let (peer, _) = listener.accept().unwrap();
            // Wait for the Connect frame to arrive, then drop it unread.
            let mut poll = libc::pollfd {
                fd: std::os::fd::AsRawFd::as_raw_fd(&peer),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one live pollfd for the call.
            assert_eq!(unsafe { libc::poll(&mut poll, 1, 3000) }, 1);
            drop(peer);
        });
        let failure = super::request_described(
            Operation::Home,
            Authority::default(),
            true,
            || Ok(socket),
            || panic!("no daemon is started"),
            |error| {
                super::read_failure_from(
                    device,
                    || Some("Could not start SSH to amd: Too many open files".into()),
                    error,
                )
            },
        )
        .unwrap_err();
        dropper.join().unwrap();
        match device {
            Some(device) => {
                let super::ReadFailure::Disconnected { device: named, detail } = &failure else {
                    panic!("{failure:?}");
                };
                assert_eq!(named, device);
                assert!(detail.contains("os error 104"), "{detail}");
                assert!(detail.ends_with("\nCould not start SSH to amd: Too many open files"));
                assert_eq!(failure.to_string(), "lost the connection to amd");
            }
            None => assert_eq!(
                failure,
                super::ReadFailure::Failed(
                    "I/O error while transferring IPC frame: Connection reset by peer (os error 104)"
                        .into()
                )
            ),
        }
    }
}
