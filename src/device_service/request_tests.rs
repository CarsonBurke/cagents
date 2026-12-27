use super::{Operation, Reply, request_as};
use crate::{
    agent_execution::Authority,
    model::{BootId, HostIncarnation, HostSessionId, HostSessionProof},
    terminal_ipc::{
        ClientEnvelope, ClientRequest, OLDEST_PROTOCOL, PROTOCOL_VERSION, ProtocolError,
        ProtocolErrorCode, ServerEnvelope, ServerMessage, ServerResponse, read_frame, write_frame,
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

fn proof() -> HostSessionProof {
    HostSessionProof {
        host_session_id: HostSessionId::new("device-request-fixture"),
        boot_id: BootId::new("fixture-boot"),
        host_incarnation: HostIncarnation::new("fixture-incarnation"),
    }
}

fn reply(peer: &mut UnixStream, request: &ClientEnvelope, message: ServerMessage) {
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

fn accepted(peer: &mut UnixStream, request: &ClientEnvelope) {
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
    let connection = ReadConnection {
        reader: super::reader::Reader::once(client),
        deadline: None,
    };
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
    for (no_start, actual) in [(true, OLDEST_PROTOCOL - 1), (false, PROTOCOL_VERSION + 1)] {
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

/// Cancelling stops named device requests (`request_named`) and file/image
/// uploads before dialling, during handshake, during authentication, and while
/// waiting for a reply, without marking the daemon as down. Runs in a process
/// of its own whose daemon socket is this test's.
#[cfg(feature = "ui")]
#[test]
fn a_cancelled_named_request_or_upload_stops_before_during_and_after_connect() {
    use super::{Unanswered, file_upload, image_upload, project_trust};
    use crate::{
        agent::Provider,
        daemon_health,
        terminal_ipc::{
            FrameCodec, MAX_FRAME_BYTES,
            capabilities::{Capabilities, Capability},
            named::Frame,
        },
    };
    const CHILD: &str = "CAGENTS_TEST_CANCELLED_NAMED_OR_UPLOAD";

    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::Builder::new().prefix("dv-").tempdir().unwrap();
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "device_service::request_tests::a_cancelled_named_request_or_upload_stops_before_during_and_after_connect",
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
    let runtime_dir = socket.parent().unwrap();
    std::fs::create_dir_all(runtime_dir).unwrap();
    let upload_path = runtime_dir.join("upload.bin");
    std::fs::write(&upload_path, b"payload").unwrap();
    let listener = crate::descriptor::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();

    #[derive(Clone, Copy, Debug)]
    enum Stage {
        BeforeConnect,
        Handshake,
        Authenticate,
        Reply,
    }

    let named = |cancellation: &file_upload::Cancellation| {
        matches!(
            project_trust::ask_device(project_trust::Request::Read, &cancellation.0),
            Err(Unanswered::Unreached(_))
        )
    };
    let chat_file = |cancellation: &file_upload::Cancellation| {
        matches!(
            file_upload::send(&upload_path, Provider::Codex, |_| Ok(()), &|| Ok(()), cancellation),
            Err(image_upload::SendError::Refused(message))
                if message == "The transfer was cancelled."
        )
    };
    let terminal_file = |cancellation: &file_upload::Cancellation| {
        matches!(
            file_upload::send_terminal(&upload_path, |_, _| {}, cancellation),
            Err(image_upload::SendError::Refused(_))
        )
    };
    let image = |cancellation: &file_upload::Cancellation| {
        matches!(
            image_upload::send(b"png-bytes", "shot.png", Provider::Codex, |_| Ok(()), cancellation),
            Err(image_upload::SendError::Refused(message))
                if message == "The transfer was cancelled."
        )
    };

    let cases: [(
        &str,
        Capabilities,
        &dyn Fn(&file_upload::Cancellation) -> bool,
    ); 4] = [
        (
            "named request",
            Capabilities::only(Capability::ProjectTrustV2),
            &named,
        ),
        ("chat file upload", Capabilities::default(), &chat_file),
        (
            "terminal file upload",
            Capabilities::only(Capability::DeviceTerminalFilePart),
            &terminal_file,
        ),
        ("image upload", Capabilities::default(), &image),
    ];

    for (name, capabilities, run) in cases {
        for stage in [
            Stage::BeforeConnect,
            Stage::Handshake,
            Stage::Authenticate,
            Stage::Reply,
        ] {
            let cancellation = file_upload::Cancellation::default();
            match stage {
                Stage::BeforeConnect => {
                    cancellation.cancel();
                    assert!(run(&cancellation), "{name} ({stage:?})");
                    assert!(
                        matches!(
                            crate::descriptor::accept(&listener),
                            Err(error) if error.kind() == io::ErrorKind::WouldBlock
                        ),
                        "{name}: cancelled before connect must not dial"
                    );
                }
                Stage::Handshake | Stage::Authenticate | Stage::Reply => {
                    thread::scope(|scope| {
                        scope.spawn(|| {
                            let mut peer = connected(&listener);
                            let hello: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
                            assert!(matches!(&hello.request, ClientRequest::Connect { .. }));
                            if !matches!(stage, Stage::Handshake) {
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
                                if matches!(stage, Stage::Reply) {
                                    accepted(&mut peer, &auth);
                                    let asked = FrameCodec::new(MAX_FRAME_BYTES)
                                        .read_decoding(&mut peer, Frame::<ClientEnvelope>::decode)
                                        .unwrap()
                                        .unwrap();
                                    match asked {
                                        Frame::Baseline(asked) => assert!(matches!(
                                            asked.request,
                                            ClientRequest::DeviceOperation {
                                                operation: Operation::StageFilePart(_)
                                                    | Operation::StageImagePart(_)
                                            }
                                        )),
                                        Frame::Named(asked) => assert!(matches!(
                                            asked.capability(),
                                            Some(
                                                Capability::ProjectTrustV2
                                                    | Capability::DeviceTerminalFilePart
                                            )
                                        )),
                                    }
                                }
                            }
                            cancellation.cancel();
                            assert!(
                                read_frame::<ClientEnvelope>(&mut peer).unwrap().is_none(),
                                "{name} ({stage:?}): the connection closes"
                            );
                        });
                        assert!(run(&cancellation), "{name} ({stage:?})");
                    });
                }
            }
            assert_eq!(
                daemon_health::current(),
                daemon_health::State::Responsive,
                "{name} ({stage:?}): giving up is no outage"
            );
        }
    }
}

/// `connect_unless_at` refuses to dial once cancelled and refuses to hand back
/// a connection when cancellation arrived while connecting or authenticating,
/// so no request is ever sent on a cancelled connection.
#[cfg(feature = "ui")]
#[test]
fn connect_unless_honors_cancellation_before_dial_and_right_after_connect() {
    use crate::process::CancellationToken;
    const CHILD: &str = "CAGENTS_TEST_CONNECT_UNLESS_POST_CONNECT";

    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::Builder::new().prefix("dv-").tempdir().unwrap();
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "device_service::request_tests::connect_unless_honors_cancellation_before_dial_and_right_after_connect",
                "--nocapture",
            ])
            .env_clear()
            .env(CHILD, "1")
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

    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let before_dial = super::connect_unless_at(
        &cancelled,
        || panic!("must not resolve socket after cancellation"),
        || panic!("must not start daemon after cancellation"),
        super::reader_message,
    )
    .err()
    .expect("cancelled token must fail before connecting");
    assert!(before_dial.contains("cancelled"), "{before_dial}");

    // Cancellation arriving during local daemon readiness still rejects the
    // connection right after authenticate, before any caller sends a request.
    let (_directory, socket, worker) = server(|peer| {
        let auth = authenticate(peer, &Authority::default());
        accepted(peer, &auth);
    });
    let during_ready = CancellationToken::new();
    let after_connect = super::connect_unless_at(
        &during_ready,
        || panic!("local readiness path uses ready_client"),
        || {
            let client = crate::control::ControlClient::connect(&socket)
                .map_err(super::ReadyError::Control)?;
            during_ready.cancel();
            Ok(client)
        },
        super::reader_message,
    )
    .err()
    .expect("cancellation arriving during connect must fail before returning");
    assert!(after_connect.contains("cancelled"), "{after_connect}");
    finished(worker);
}

/// Replacing or inspecting a large file on a slow disk takes as long as
/// reading it for its digest, so both `Request::Look` and `Request::Replace`
/// get `FILE_DIGEST_DEADLINE` rather than the ordinary 120-second operation
/// budget.
#[cfg(feature = "ui")]
#[test]
fn file_replace_look_and_replace_use_the_file_digest_deadline() {
    use super::file_replace;
    use crate::{
        control::{DEVICE_OPERATION_DEADLINE, FILE_DIGEST_DEADLINE},
        fs_safety::FileRevision,
        terminal_ipc::{
            FrameCodec, MAX_FRAME_BYTES,
            capabilities::{Capabilities, Capability},
            named::Frame,
        },
    };

    assert!(FILE_DIGEST_DEADLINE > DEVICE_OPERATION_DEADLINE);
    let fixture = tempfile::tempfile().unwrap();
    let revision = FileRevision::of(&fixture).unwrap();

    let requests = [
        file_replace::Request::Look {
            root: PathBuf::from("/device"),
            path: PathBuf::from("archive.tar"),
        },
        file_replace::Request::Replace {
            root: PathBuf::from("/device"),
            path: PathBuf::from("archive.tar"),
            expected: "0".repeat(64),
            revision,
            staged: None,
            sha256: "1".repeat(64),
        },
    ];

    for req in requests {
        let (client_stream, mut peer) = UnixStream::pair().unwrap();
        let observed = client_stream.try_clone().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        peer.set_write_timeout(Some(Duration::from_secs(3)))
            .unwrap();

        let expected_req = req.clone();
        let peer_thread = thread::spawn(move || {
            let hello: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
            assert!(matches!(&hello.request, ClientRequest::Connect { .. }));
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
            write_frame(
                &mut peer,
                &Capabilities::only(Capability::DeviceFileReplace).with_frame(welcome),
            )
            .unwrap();

            let asked = FrameCodec::new(MAX_FRAME_BYTES)
                .read_decoding(&mut peer, Frame::<ClientEnvelope>::decode)
                .unwrap()
                .unwrap();
            let Frame::Named(asked) = asked else {
                panic!("file_replace sends a named request");
            };
            assert_eq!(asked.capability(), Some(Capability::DeviceFileReplace));
            assert_eq!(
                asked.decode_payload::<file_replace::Request>().unwrap(),
                expected_req
            );

            // DeadlineWriter set SO_SNDTIMEO to the remaining request budget
            // before writing the frame above.
            let write_timeout = observed
                .write_timeout()
                .unwrap()
                .expect("file_replace sets a request deadline");
            assert!(
                write_timeout > DEVICE_OPERATION_DEADLINE,
                "expected FILE_DIGEST_DEADLINE ({FILE_DIGEST_DEADLINE:?}), got {write_timeout:?}"
            );
            assert!(
                write_timeout <= FILE_DIGEST_DEADLINE,
                "deadline must not exceed FILE_DIGEST_DEADLINE ({FILE_DIGEST_DEADLINE:?}), got {write_timeout:?}"
            );
        });

        let mut client = crate::control::ControlClient::from_stream(client_stream).unwrap();
        let failed = |error| file_replace::Failure::Failed(super::reader_message(error));
        // Dropping `peer` after the assertions ends the wait at once.
        assert!(matches!(
            file_replace::request(&mut client, req, failed),
            Err(file_replace::Failure::Failed(_))
        ));
        peer_thread.join().unwrap();
    }
}

#[test]
fn connect_described_with_socket_returns_reusable_authenticated_client() {
    let (_directory, socket, worker) = server(|peer| {
        successful_user(peer);
        let second: ClientEnvelope = read_frame(peer).unwrap().unwrap();
        assert_eq!(second.proof, Some(proof()));
        assert!(matches!(
            &second.request,
            ClientRequest::DeviceOperation {
                operation: Operation::Home
            }
        ));
        reply(
            peer,
            &second,
            ServerMessage::Response {
                response: ServerResponse::DeviceOperation { reply: home() },
            },
        );
    });
    let expected_socket = socket.clone();
    let (connected_socket, mut client) = super::connect_described_with_socket(
        Authority::default(),
        false,
        || panic!("ordinary User retains the readiness path"),
        || {
            let client = crate::control::ControlClient::connect(&socket)
                .map_err(super::ReadyError::Control)?;
            Ok(crate::terminal::ReadyDaemon {
                socket: socket.clone(),
                client,
            })
        },
        super::refusable,
    )
    .unwrap();
    assert_eq!(connected_socket, expected_socket);
    assert_eq!(client.device_operation(Operation::Home).unwrap(), home());
    assert_eq!(client.device_operation(Operation::Home).unwrap(), home());
    drop(client);
    finished(worker);
}

#[test]
fn control_and_startup_errors_classify_transport_loss_by_type() {
    use crate::{
        control::ControlError,
        terminal::HostedTerminalStartError,
        terminal_ipc::{DAEMON_STOPPING, DAEMON_TAKING_OVER, FrameError},
    };

    for error in [
        ControlError::Connect(io::Error::new(
            io::ErrorKind::ConnectionRefused,
            "reworded ssh dial error",
        )),
        ControlError::Configure(io::Error::other("reworded socket option error")),
        ControlError::ConnectionClosed,
        ControlError::ConnectionRejected {
            code: ProtocolErrorCode::TerminalUnavailable,
            message: "reworded rejection".into(),
            retryable: true,
        },
        ControlError::Frame(FrameError::Io(io::Error::new(
            io::ErrorKind::ConnectionReset,
            "reworded reset",
        ))),
        ControlError::ReplyTimeout {
            timeout: Duration::from_secs(30),
            error: FrameError::Io(io::Error::new(io::ErrorKind::TimedOut, "timed out")),
        },
        ControlError::NotSent(Box::new(ControlError::ConnectionClosed)),
        ControlError::Unacknowledged(Box::new(ControlError::ReplyTimeout {
            timeout: Duration::from_secs(5),
            error: FrameError::Io(io::Error::new(io::ErrorKind::TimedOut, "timed out")),
        })),
        ControlError::Remote {
            code: ProtocolErrorCode::DaemonShutdownCommitted,
            message: "completely reworded shutdown wording".into(),
            retryable: true,
        },
        ControlError::Remote {
            code: ProtocolErrorCode::StartupRecoveryHeld,
            message: "completely reworded recovery wording".into(),
            retryable: false,
        },
        ControlError::Remote {
            code: ProtocolErrorCode::TerminalUnavailable,
            message: format!("{DAEMON_STOPPING} Waiting for sessions."),
            retryable: true,
        },
        ControlError::Remote {
            code: ProtocolErrorCode::TerminalUnavailable,
            message: DAEMON_TAKING_OVER.into(),
            retryable: true,
        },
    ] {
        assert!(error.is_transport_loss(), "{error:?}");
    }

    for error in [
        ControlError::Remote {
            code: ProtocolErrorCode::InvalidRequest,
            message: "gh: Bad credentials (HTTP 401)".into(),
            retryable: false,
        },
        ControlError::Remote {
            code: ProtocolErrorCode::InvalidRequest,
            message: "lost the connection to something".into(),
            retryable: false,
        },
        ControlError::Remote {
            code: ProtocolErrorCode::PermissionDenied,
            message: "forbidden".into(),
            retryable: false,
        },
        ControlError::UnsupportedVersion { actual: 1 },
        ControlError::DeviceAccess("access denied".into()),
        ControlError::IncompleteProof,
        ControlError::ProofMismatch,
        ControlError::Frame(FrameError::InvalidLength {
            actual: 0,
            maximum: 64,
        }),
    ] {
        assert!(!error.is_transport_loss(), "{error:?}");
    }

    for error in [
        HostedTerminalStartError::SocketPath(io::Error::other("device connection is closed")),
        HostedTerminalStartError::StillStopping,
        HostedTerminalStartError::UpdateInProgress(crate::instance::UpdateInProgress),
        HostedTerminalStartError::HostProtocol(ControlError::ConnectionRejected {
            code: ProtocolErrorCode::DaemonShutdownCommitted,
            message: "reworded".into(),
            retryable: true,
        }),
    ] {
        assert!(error.is_transport_loss(), "{error:?}");
        assert!(matches!(
            super::ready_error(error, true),
            super::ReadyError::Transport(_)
        ));
    }

    for error in [
        HostedTerminalStartError::NewerStore,
        HostedTerminalStartError::HostProtocol(ControlError::IncompleteProof),
    ] {
        assert!(!error.is_transport_loss(), "{error:?}");
        assert!(matches!(
            super::ready_error(error, true),
            super::ReadyError::Other(_)
        ));
    }
}

#[cfg(feature = "ui")]
#[test]
fn request_for_reader_typed_preserves_transport_drops_and_remote_answers() {
    use super::{ReaderError, ReadyError, request_for_reader_typed_with};
    use crate::{control::ControlError, terminal_ipc::FrameError};

    assert!(matches!(
        ReaderError::from_control(ControlError::DeviceReadTimeout),
        ReaderError::TransportDrop(_)
    ));
    assert!(matches!(
        ReaderError::from_control(ControlError::Frame(FrameError::Io(io::Error::new(
            io::ErrorKind::ConnectionReset,
            "reset",
        )))),
        ReaderError::TransportDrop(_)
    ));
    assert_eq!(
        ReaderError::from_control(ControlError::Remote {
            code: ProtocolErrorCode::DaemonShutdownCommitted,
            message: "reworded shutdown notice".into(),
            retryable: true,
        }),
        ReaderError::TransportDrop("reworded shutdown notice".into())
    );
    assert_eq!(
        ReaderError::from_control(ControlError::Remote {
            code: ProtocolErrorCode::InvalidRequest,
            message: "lost the connection to upstream".into(),
            retryable: false,
        }),
        ReaderError::Other("lost the connection to upstream".into())
    );

    // A closed device bridge socket surfaces as a typed TransportDrop.
    let closed = request_for_reader_typed_with(
        Operation::Home,
        Authority::default(),
        true,
        || Err(io::Error::other("device connection is closed")),
        || panic!("no-start path does not call ready_client"),
    )
    .unwrap_err();
    assert!(
        matches!(closed, ReaderError::TransportDrop(_)),
        "{closed:?}"
    );

    // A readiness transport error surfaces as a typed TransportDrop.
    let updating = request_for_reader_typed_with(
        Operation::Home,
        Authority::default(),
        false,
        || panic!("ready_client path does not call selected_socket"),
        || Err(ReadyError::Transport("reworded update in progress".into())),
    )
    .unwrap_err();
    assert_eq!(
        updating,
        ReaderError::TransportDrop("reworded update in progress".into())
    );

    // A remote daemon error reply surfaces as ReaderError::Other.
    let (_directory, socket, worker) = server(|peer| {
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
            ServerMessage::Error(ProtocolError::new(
                ProtocolErrorCode::InvalidRequest,
                "The device checkout could not be found",
                false,
            )),
        );
    });
    let refused = request_for_reader_typed_with(
        Operation::Home,
        Authority::default(),
        true,
        || Ok(socket),
        || panic!("no-start path does not call ready_client"),
    )
    .unwrap_err();
    finished(worker);
    assert_eq!(
        refused,
        ReaderError::Other("The device checkout could not be found".into())
    );

    // Dropping the stream after receiving the request surfaces as TransportDrop.
    let (_directory, socket, worker) = server(|peer| {
        let auth = authenticate(peer, &Authority::default());
        accepted(peer, &auth);
        let operation: ClientEnvelope = read_frame(peer).unwrap().unwrap();
        assert_eq!(operation.proof, Some(proof()));
        peer.shutdown(std::net::Shutdown::Write).unwrap();
    });
    let dropped = request_for_reader_typed_with(
        Operation::Home,
        Authority::default(),
        true,
        || Ok(socket),
        || panic!("no-start path does not call ready_client"),
    )
    .unwrap_err();
    finished(worker);
    assert!(
        matches!(dropped, ReaderError::TransportDrop(_)),
        "{dropped:?}"
    );
}

/// Reads on the connections that earlier reads left.
#[cfg(feature = "ui")]
mod kept_connections {
    use super::super::reader::{Kept, Reader, repeats};
    use super::*;
    use crate::control::{ControlClient, ControlError};
    use crate::repository::{RepositoryRequest, ReviewOperation};
    use std::sync::mpsc;

    /// What the device does with an authenticated connection's next request.
    #[derive(Clone, Copy)]
    enum Then {
        Answer,
        /// It answers that the read failed.
        Refuse,
        /// It reads the request, and the connection is lost.
        Lose,
        /// The connection is lost before another request.
        Close,
    }

    struct Fixture {
        _directory: tempfile::TempDir,
        socket: PathBuf,
        kept: &'static Kept,
        /// Each operation the device read, with the connection it came on.
        read: mpsc::Receiver<(usize, Operation)>,
        /// Each connection the device closed by itself.
        closed: mpsc::Receiver<usize>,
    }

    /// Serves one connection for each of `connections`, then no more. One
    /// that has done all it says stays open.
    fn device(connections: Vec<Vec<Then>>) -> Fixture {
        device_left_for(Duration::from_secs(60), connections)
    }

    /// [`device`], whose connections are kept while they wait less than
    /// `idle`.
    fn device_left_for(idle: Duration, connections: Vec<Vec<Then>>) -> Fixture {
        let directory = tempfile::Builder::new().prefix("dv-").tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let listener = crate::descriptor::bind(&socket).unwrap();
        let (note, read) = mpsc::channel();
        let (note_closed, closed) = mpsc::channel();
        thread::spawn(move || {
            for (number, script) in connections.into_iter().enumerate() {
                let Ok((mut peer, _)) = crate::descriptor::accept(&listener) else {
                    return;
                };
                let (note, note_closed) = (note.clone(), note_closed.clone());
                thread::spawn(move || {
                    let hello: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
                    reply(
                        &mut peer,
                        &hello,
                        ServerMessage::Response {
                            response: ServerResponse::Connected {
                                proof: proof(),
                                resumed: vec![],
                            },
                        },
                    );
                    let auth = authenticate(&mut peer, &Authority::default());
                    accepted(&mut peer, &auth);
                    for then in script {
                        if matches!(then, Then::Close) {
                            break;
                        }
                        let Ok(Some(request)) = read_frame::<ClientEnvelope>(&mut peer) else {
                            return;
                        };
                        let ClientRequest::DeviceOperation { operation } = &request.request else {
                            panic!("only device operations are asked here");
                        };
                        note.send((number, operation.clone())).unwrap();
                        let message = match then {
                            Then::Answer => ServerMessage::Response {
                                response: ServerResponse::DeviceOperation { reply: home() },
                            },
                            Then::Refuse => ServerMessage::Error(ProtocolError::new(
                                ProtocolErrorCode::InvalidRequest,
                                "not there",
                                false,
                            )),
                            Then::Lose | Then::Close => break,
                        };
                        reply(&mut peer, &request, message);
                    }
                    drop(peer);
                    let _ = note_closed.send(number);
                });
            }
        });
        Fixture {
            _directory: directory,
            socket,
            kept: Box::leak(Box::new(Kept::new(idle))),
            read,
            closed,
        }
    }

    impl Fixture {
        fn reader(&self) -> Reader {
            Reader::open_kept(self.kept, self.socket.clone(), || {
                let mut client = ControlClient::connect(&self.socket)?;
                client.authenticate(Authority::default())?;
                Ok::<_, ControlError>(client)
            })
            .unwrap()
        }

        fn ask(&self, operation: Operation) -> Result<Reply, ControlError> {
            let repeats = repeats(&operation);
            self.reader()
                .operation(operation, repeats, ControlClient::device_operation)
        }

        /// The connections the operations so far came on.
        fn connections(&self) -> Vec<usize> {
            self.read.try_iter().map(|(number, _)| number).collect()
        }
    }

    fn write() -> Operation {
        Operation::Write {
            root: "/device".into(),
            path: "file".into(),
            expected: String::new(),
            content: String::new(),
        }
    }

    /// Long enough for every read in a test, which then waits to be asked.
    const ON: [Then; 4] = [Then::Answer; 4];

    #[test]
    fn a_read_goes_on_with_the_connection_the_last_one_left() {
        let device = device(vec![vec![Then::Answer, Then::Refuse, Then::Answer]]);
        assert_eq!(device.ask(Operation::Home).unwrap(), home());
        assert!(matches!(
            device.ask(Operation::Home),
            Err(ControlError::Remote { .. })
        ));
        assert_eq!(device.ask(Operation::Home).unwrap(), home());
        assert_eq!(device.connections(), [0, 0, 0]);
    }

    #[test]
    fn reads_at_once_each_have_a_connection_and_leave_only_a_few() {
        let device = device(vec![ON.to_vec(); 6]);
        let mut readers: Vec<_> = (0..6).map(|_| device.reader()).collect();
        for reader in &mut readers {
            reader
                .operation(Operation::Home, true, ControlClient::device_operation)
                .unwrap();
        }
        let mut connections = device.connections();
        connections.sort_unstable();
        assert_eq!(connections, [0, 1, 2, 3, 4, 5]);
        drop(readers);
        assert_eq!(device.kept.len(), 4);
    }

    #[test]
    fn a_connection_that_ended_while_kept_is_not_asked() {
        let device = device(vec![vec![Then::Answer, Then::Close], ON.to_vec()]);
        device.ask(Operation::Home).unwrap();
        assert_eq!(
            device.closed.recv_timeout(Duration::from_secs(3)).unwrap(),
            0
        );
        device.ask(Operation::Home).unwrap();
        assert_eq!(device.connections(), [0, 1]);
    }

    #[test]
    fn a_read_lost_with_a_kept_connection_is_asked_once_more() {
        let device = device(vec![
            vec![Then::Answer, Then::Lose],
            vec![Then::Answer, Then::Lose],
            vec![Then::Lose],
        ]);
        device.ask(Operation::Home).unwrap();
        assert_eq!(device.ask(Operation::Home).unwrap(), home());
        assert_eq!(device.connections(), [0, 0, 1]);
        // The new connection's own loss is the reader's to hear of.
        let error = device.ask(Operation::Home).unwrap_err();
        assert!(error.is_connection_closed(), "{error}");
        assert_eq!(device.connections(), [1, 2]);
    }

    #[test]
    fn a_change_is_asked_once_on_a_connection_of_its_own() {
        let device = device(vec![ON.to_vec(), vec![Then::Lose], ON.to_vec()]);
        device.ask(Operation::Home).unwrap();
        let error = device.ask(write()).unwrap_err();
        assert!(error.is_connection_closed(), "{error}");
        assert_eq!(device.connections(), [0, 1]);
        device.ask(Operation::Home).unwrap();
        assert_eq!(device.connections(), [2]);
    }

    #[test]
    fn a_connection_nobody_reads_on_closes_after_a_while() {
        let idle = Duration::from_millis(50);
        let device = device_left_for(idle, vec![ON.to_vec(); 2]);
        for connection in 0..2 {
            device.ask(Operation::Home).unwrap();
            assert_eq!(device.connections(), [connection]);
            // Nothing else is read meanwhile.
            let until = Instant::now() + Duration::from_secs(3);
            while device.kept.len() > 0 {
                assert!(Instant::now() < until, "it is still kept");
                thread::sleep(Duration::from_millis(5));
            }
        }
    }

    fn repository(request: &RepositoryRequest) -> Operation {
        Operation::Repository(serde_json::to_string(request).unwrap())
    }

    fn review(operation: ReviewOperation) -> Operation {
        repository(&RepositoryRequest::Review {
            worktree: "/device".into(),
            operation,
        })
    }

    /// One of every operation of a review that changes GitHub.
    fn github_changes() -> Vec<ReviewOperation> {
        use crate::github::{
            AddReviewThreadRequest, ReplyToThreadRequest, ReviewEvent, ReviewThreadSubject,
            SubmitReviewRequest,
        };
        use crate::github_identity::{GitHubRepoKey, PullRequestKey};
        let repository = GitHubRepoKey::new("github.com", None, "octo-org", "demo").unwrap();
        let thread = AddReviewThreadRequest {
            review_id: "PRR_1".into(),
            path: "src/lib.rs".into(),
            subject: ReviewThreadSubject::File,
            body: "Why?".into(),
        };
        vec![
            ReviewOperation::StartReview {
                repository: repository.clone(),
                pull_request_id: "PR_1".into(),
                commit_oid: "a".repeat(40),
            },
            ReviewOperation::AddThread {
                repository: repository.clone(),
                request: thread.clone(),
            },
            ReviewOperation::AddSingleThread {
                key: PullRequestKey::new(repository.clone(), 7).unwrap(),
                commit: "a".repeat(40),
                request: thread,
            },
            ReviewOperation::Reply {
                repository: repository.clone(),
                request: ReplyToThreadRequest {
                    thread_id: "PRRT_1".into(),
                    review_id: None,
                    body: "Done".into(),
                },
            },
            ReviewOperation::UpdateComment {
                repository: repository.clone(),
                comment_id: "PRRC_1".into(),
                body: "Edited".into(),
            },
            ReviewOperation::DeleteComment {
                repository: repository.clone(),
                comment_id: "PRRC_1".into(),
            },
            ReviewOperation::Submit {
                repository: repository.clone(),
                request: SubmitReviewRequest {
                    pull_request_id: "PR_1".into(),
                    commit_oid: "a".repeat(40),
                    review_id: None,
                    event: ReviewEvent::Comment,
                    body: "Looks good".into(),
                },
            },
            ReviewOperation::Discard {
                repository: repository.clone(),
                review_id: "PRR_1".into(),
            },
            ReviewOperation::ResolveThread {
                repository: repository.clone(),
                thread_id: "PRRT_1".into(),
                resolved: true,
            },
            ReviewOperation::SetFileViewed {
                repository: repository.clone(),
                pull_request_id: "PR_1".into(),
                path: "src/lib.rs".into(),
                viewed: true,
            },
            ReviewOperation::SetFilesViewed {
                repository: repository.clone(),
                pull_request_id: "PR_1".into(),
                paths: vec!["src/lib.rs".into()],
                viewed: true,
            },
            ReviewOperation::AddComment {
                repository,
                pull_request_id: "PR_1".into(),
                body: "A comment".into(),
            },
        ]
    }

    #[test]
    fn only_what_reads_goes_on_a_kept_connection() {
        use crate::terminal_ipc::named::{AccountModels, AccountsHistory, Asked, Operation as _};
        let worktree = PathBuf::from("/device");
        assert!(repeats(&Operation::AccountsRead));
        assert!(repeats(&repository(&RepositoryRequest::Stashes {
            worktree: worktree.clone()
        })));
        assert!(repeats(&review(ReviewOperation::Remotes)));
        assert!(!repeats(&write()));
        assert!(!repeats(&repository(&RepositoryRequest::Fetch {
            worktree: worktree.clone(),
            remote: "origin".into(),
        })));
        assert!(!repeats(&repository(
            &RepositoryRequest::CreatePullRequest {
                worktree,
                request: serde_json::from_value(serde_json::json!({
                    "repository": { "host": "github.com", "owner": "o", "name": "n" },
                    "base": "main",
                    "head": "work",
                    "title": "t",
                    "body": "",
                    "draft": false,
                    "labels": [],
                    "reviewers": [],
                }))
                .unwrap(),
            }
        )));
        for change in github_changes() {
            assert!(!repeats(&review(change.clone())), "{change:?}");
        }
        // Only who wrote these can say what they ask.
        assert!(!repeats(&Operation::Repository("a newer request".into())));
        assert!(!repeats(&Operation::ConversationHistory("{}".into())));
        // Read without an `Operation`.
        assert_eq!(AccountsHistory.asked(), Asked::Again);
        assert_eq!(AccountModels { accounts: vec![] }.asked(), Asked::Again);
    }

    /// A review reports a change whose answer was lost as one that may have
    /// been made, which holds only while it is sent once and the loss is told.
    #[test]
    fn a_change_to_github_lost_with_its_connection_is_sent_once() {
        for change in github_changes() {
            // Each connection answers a read, and loses what comes next.
            let device = device(vec![vec![Then::Answer, Then::Lose], vec![Then::Lose]]);
            device.ask(Operation::Home).unwrap();
            assert_eq!(device.kept.len(), 1);
            let error = device.ask(review(change.clone())).unwrap_err();
            assert!(error.is_connection_closed(), "{change:?}: {error}");
            assert_eq!(device.connections(), [0, 1], "{change:?}");
        }
    }
}
