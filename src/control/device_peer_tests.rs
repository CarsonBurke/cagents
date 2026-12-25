//! Framed peer capability exchange and renewal with private test daemons.
use super::*;
use crate::{
    agent_execution::{Lineage, Operation, Reply, permission::StatedCeiling},
    automations::{Request as AutomationRequest, Response as AutomationResponse},
    device_trust::{CAPABILITY_RENEWAL, Claim, SECRET_BYTES},
    model::{BootId, HostIncarnation, HostSessionId},
    terminal::ipc::{ProtocolError, local_daemon_socket_path},
};

fn proof() -> HostSessionProof {
    HostSessionProof {
        host_session_id: HostSessionId::new("device"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("host"),
    }
}

fn respond(stream: &mut UnixStream, request_id: u64, message: ServerMessage) {
    write_frame(
        stream,
        &ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(request_id),
            proof: proof(),
            message,
        },
    )
    .unwrap();
}

fn accept_handshake(server: &mut UnixStream) {
    server
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let connect: ClientEnvelope = read_frame(server).unwrap().unwrap();
    assert!(matches!(connect.request, ClientRequest::Connect { .. }));
    respond(
        server,
        connect.request_id,
        ServerMessage::Response {
            response: ServerResponse::Connected {
                proof: proof(),
                resumed: vec![],
            },
        },
    );
}

/// Answer the handshake, serve the expected requests and require EOF.
fn serve(
    mut server: UnixStream,
    mut reply: impl FnMut(ClientRequest) -> ServerMessage,
    requests: usize,
) {
    accept_handshake(&mut server);
    for _ in 0..requests {
        let request: ClientEnvelope = read_frame(&mut server).unwrap().unwrap();
        let message = reply(request.request);
        respond(&mut server, request.request_id, message);
    }
    assert!(
        read_frame::<ClientEnvelope>(&mut server).unwrap().is_none(),
        "the connection sent a request it was not expected to"
    );
}

fn device(
    reply: impl FnMut(ClientRequest) -> ServerMessage + Send + 'static,
    requests: usize,
) -> (ControlClient, thread::JoinHandle<()>) {
    let (client, server) = UnixStream::pair().unwrap();
    let served = thread::spawn(move || serve(server, reply, requests));
    (ControlClient::from_stream(client).unwrap(), served)
}

fn challenge_then_capability(token: &'static str) -> impl FnMut(ClientRequest) -> ServerMessage {
    move |request| ServerMessage::Response {
        response: match request {
            ClientRequest::PeerChallenge => ServerResponse::PeerChallenge {
                nonce: [3; SECRET_BYTES],
            },
            ClientRequest::PeerAuthenticate { .. } => ServerResponse::PeerAuthenticated {
                authority: Authority::session(token.into()),
            },
            other => panic!("only a proof was expected, not {other:?}"),
        },
    }
}

/// This computer's daemon, vouching for the session.
fn vouches(request: ClientRequest, _: Option<Instant>) -> Result<ServerResponse, ControlError> {
    let ClientRequest::SignDeviceChallenge {
        authority,
        device,
        nonce,
    } = request
    else {
        panic!("only a signature was expected");
    };
    assert_eq!(authority, Authority::session("own-session".into()));
    assert_eq!(device, "devx");
    assert_eq!(nonce, [3; SECRET_BYTES]);
    Ok(ServerResponse::DeviceProof {
        peer: uuid::Uuid::nil(),
        claim: Claim {
            lineage: Lineage(TerminalId::new()),
            ceiling: StatedCeiling {
                provider: None,
                mode: None,
            },
        },
        proof: [4; SECRET_BYTES],
    })
}

/// This computer's daemon, after a person stopped sessions using the device.
fn refuses(_: ClientRequest, _: Option<Instant>) -> Result<ServerResponse, ControlError> {
    let error = ProtocolError::new(
        ProtocolErrorCode::PermissionDenied,
        "Sessions on this computer may not use devx",
        false,
    );
    Err(ControlError::Remote {
        code: error.code,
        message: error.message,
        retryable: error.retryable,
    })
}

fn proved(client: &mut ControlClient, age: Duration) {
    client.device_peer = Some(DevicePeer {
        capability: Authority::session("peer-first".into()),
        proved: Instant::now().checked_sub(age).unwrap(),
        session: Authority::session("own-session".into()),
        device: "devx".into(),
    });
}

#[test]
fn a_proved_connection_proves_itself_again_before_any_request_once_due() {
    let (mut client, served) = device(challenge_then_capability("peer-renewed"), 2);
    // Not yet due: the request goes as it is, with no proof.
    proved(&mut client, Duration::ZERO);
    assert_eq!(
        client
            .for_device_with(ClientRequest::List, vouches, None)
            .unwrap(),
        ClientRequest::List
    );
    // Due, even before a request that carries no authority, such as the
    // snapshots a terminal wait polls with.
    proved(&mut client, CAPABILITY_RENEWAL);
    let before = Instant::now();
    assert_eq!(
        client
            .for_device_with(ClientRequest::List, vouches, None)
            .unwrap(),
        ClientRequest::List
    );
    let peer = client.device_peer.as_ref().unwrap();
    assert_eq!(peer.capability, Authority::session("peer-renewed".into()));
    assert!(peer.proved >= before);
    drop(client);
    served.join().unwrap();
}

#[test]
fn terminal_events_can_interleave_with_both_replies_to_a_bounded_renewal() {
    let terminal_id = TerminalId::new();
    let (stream, server) = UnixStream::pair().unwrap();
    let mut events = server.try_clone().unwrap();
    let served = thread::spawn(move || {
        let mut sequence = 0;
        let mut reply = challenge_then_capability("peer-renewed");
        serve(
            server,
            |request| {
                sequence += 1;
                write_frame(
                    &mut events,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: None,
                        proof: proof(),
                        message: ServerMessage::Event {
                            terminal_id,
                            sequence,
                            event: crate::terminal::ipc::WireTerminalEvent::Bell,
                        },
                    },
                )
                .unwrap();
                reply(request)
            },
            2,
        );
    });
    let mut client = ControlClient::from_stream(stream).unwrap();
    client.terminal_streams.insert(terminal_id);
    proved(&mut client, CAPABILITY_RENEWAL);
    let request = ClientRequest::Snapshot {
        terminal_id,
        after_generation: 0,
    };
    assert_eq!(
        client
            .for_device_with(
                request.clone(),
                vouches,
                Some(Instant::now() + Duration::from_secs(2)),
            )
            .unwrap(),
        request
    );
    assert_eq!(
        client.device_peer.as_ref().unwrap().capability,
        Authority::session("peer-renewed".into())
    );
    drop(client);
    served.join().unwrap();
}

#[test]
fn a_refused_renewal_ends_the_connections_use_of_the_device() {
    let (mut client, served) = device(challenge_then_capability("unused"), 1);
    proved(&mut client, CAPABILITY_RENEWAL);
    let error = client
        .for_device_with(ClientRequest::List, refuses, None)
        .unwrap_err();
    assert!(
        matches!(&error, ControlError::DeviceAccess(message) if message == "Sessions on this computer may not use devx"),
        "{error:?}"
    );
    assert!(client.device_peer.is_none());
    drop(client);
    served.join().unwrap();
}

#[test]
fn a_terminal_listing_uses_its_deadline_during_device_renewal() {
    let (client, mut peer) = UnixStream::pair().unwrap();
    thread::scope(|scope| {
        let (finished, result) = std::sync::mpsc::channel();
        scope.spawn(move || {
            let connect: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
            respond(
                &mut peer,
                connect.request_id,
                ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: proof(),
                        resumed: vec![],
                    },
                },
            );
            let renew: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
            assert_eq!(renew.request, ClientRequest::PeerChallenge);
            result.recv_timeout(Duration::from_secs(4)).unwrap();
        });
        let mut client = ControlClient::from_stream(client).unwrap();
        proved(&mut client, CAPABILITY_RENEWAL);
        let result = client.list_until(Instant::now() + Duration::from_secs(2));
        finished.send(()).unwrap();
        assert!(matches!(result, Err(ControlError::TerminalListTimeout)));
        assert!(client.device_peer.is_none());
    });
}

const PRIVATE_CHILD: &str = "CAGENTS_TEST_DEVICE_PEER_CHILD";
const LOCAL_TOKEN: &str = "synthetic-local-session";

#[test]
fn translates_session_authority_over_framed_connections() {
    in_private_device_fixture(exercise_framed_translation);
}

#[test]
fn a_device_that_would_show_a_sessions_prompt_as_the_persons_is_not_sent_it() {
    in_private_device_fixture(exercise_follow_ups);
}

#[test]
fn a_progressing_device_snapshot_uses_the_current_attach_replay() {
    in_private_device_fixture(exercise_progressing_snapshot);
}

#[test]
fn candidates_and_pages_carry_the_device_capability_not_the_sessions_own() {
    in_private_device_fixture(exercise_candidates_and_pages);
}

fn in_private_device_fixture(exercise: fn()) {
    if std::env::var_os(PRIVATE_CHILD).is_some() {
        let config = crate::device::configuration_path().unwrap();
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        fs::write(
            config,
            br#"{"devices":[{"name":"devx","host":"peer-fixture.invalid"}]}"#,
        )
        .unwrap();
        crate::device::select(Some("devx")).unwrap();
        exercise();
        return;
    }

    // Device selection is process-wide, and the signer discovers its socket
    // through the environment. Keep both private to this test.
    let root = tempfile::Builder::new().prefix("peer-").tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let selector = thread::current().name().unwrap().to_owned();
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &selector, "--nocapture"])
        .env_clear()
        .env(PRIVATE_CHILD, "1")
        .env("HOME", &root)
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_RUNTIME_DIR", root.join("run"))
        .current_dir(&root)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed"));
}

fn exercise_framed_translation() {
    use std::{fs, os::unix::fs::DirBuilderExt};

    let socket = local_daemon_socket_path().unwrap();
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(socket.parent().unwrap())
        .unwrap();
    let listener = crate::descriptor::bind(socket).unwrap();

    let authority = Authority::session(LOCAL_TOKEN.into());
    let peer_authority = Authority::session("peer-framed-fixture".into());
    let automation = AutomationRequest::List {
        after: None,
        limit: 7,
    };
    let candidates = crate::candidates::Request::List {
        project: None,
        before: None,
        limit: 7,
    };
    let peer = uuid::Uuid::new_v4();
    let claim = Claim {
        lineage: Lineage(TerminalId::new()),
        ceiling: StatedCeiling {
            provider: None,
            mode: None,
        },
    };
    let signature = [9; SECRET_BYTES];
    let response = |response| ServerMessage::Response { response };
    let nonce = [5; SECRET_BYTES];
    let signer = local_signer(&listener, nonce, peer, claim.clone(), signature);
    let (mut client, served) = framed_device([
        (
            ClientRequest::PeerChallenge,
            response(ServerResponse::PeerChallenge { nonce }),
        ),
        (
            ClientRequest::PeerAuthenticate {
                peer,
                claim: claim.clone(),
                proof: signature,
            },
            response(ServerResponse::PeerAuthenticated {
                authority: peer_authority.clone(),
            }),
        ),
        (
            ClientRequest::Agent {
                authority: peer_authority.clone(),
                operation: Operation::List,
            },
            response(ServerResponse::Agent(Reply::Listed(vec![]))),
        ),
        (
            ClientRequest::Automation {
                authority: peer_authority.clone(),
                operation: automation.clone(),
            },
            response(ServerResponse::Automation(AutomationResponse::Listed(
                vec![],
            ))),
        ),
        (
            ClientRequest::Candidates {
                authority: peer_authority.clone(),
                request: candidates.clone(),
            },
            response(ServerResponse::Candidates(Box::new(
                crate::candidates::Response::ByChannel(None),
            ))),
        ),
        (
            ClientRequest::Authenticate {
                authority: peer_authority.clone(),
            },
            response(ServerResponse::Accepted),
        ),
    ]);
    assert!(matches!(
        client.agent(authority.clone(), Operation::List).unwrap(),
        Reply::Listed(entries) if entries.is_empty()
    ));
    assert!(matches!(
        client.automation(authority.clone(), automation).unwrap(),
        AutomationResponse::Listed(entries) if entries.is_empty()
    ));
    assert_eq!(
        client.candidates(authority.clone(), candidates).unwrap(),
        crate::candidates::Response::ByChannel(None)
    );
    client.authenticate(authority.clone()).unwrap();
    // What a request sent by name carries, such as a page to show.
    assert_eq!(
        client.device_authority(authority.clone()).unwrap(),
        peer_authority
    );
    drop(client);
    served.join().unwrap();
    signer.join().unwrap();

    // A fresh connection needs its own proof. A refused proof must stop
    // the business request, even after a successful connection.
    let nonce = [6; SECRET_BYTES];
    let signature = [10; SECRET_BYTES];
    let signer = local_signer(&listener, nonce, peer, claim.clone(), signature);
    let refusal = "The device refused this computer's proof";
    let (mut client, served) = framed_device([
        (
            ClientRequest::PeerChallenge,
            response(ServerResponse::PeerChallenge { nonce }),
        ),
        (
            ClientRequest::PeerAuthenticate {
                peer,
                claim: claim.clone(),
                proof: signature,
            },
            ServerMessage::Error(ProtocolError::new(
                ProtocolErrorCode::PermissionDenied,
                refusal,
                false,
            )),
        ),
    ]);
    let error = client.authenticate(authority.clone()).unwrap_err();
    assert!(
        matches!(&error, ControlError::DeviceAccess(message) if message == refusal),
        "{error:?}"
    );
    drop(client);
    served.join().unwrap();
    signer.join().unwrap();

    // Once the name is saved for another computer, what this one signs for it
    // stays off the connection that still stands to the old one, which hears
    // no more than its own challenge being asked for. The other computer may
    // answer at the old one's address: the old one never gave an ID.
    let elsewhere = r#"{"devices":[{"name":"devx","host":"another-fixture.invalid"}]}"#.to_owned();
    let same_address = format!(
        r#"{{"devices":[{{"name":"devx","host":"peer-fixture.invalid","device_id":"{}"}}]}}"#,
        uuid::Uuid::new_v4()
    );
    for saved in [elsewhere, same_address] {
        fs::write(crate::device::configuration_path().unwrap(), &saved).unwrap();
        let signer = local_signer(&listener, nonce, peer, claim.clone(), signature);
        let (mut client, served) = framed_device([(
            ClientRequest::PeerChallenge,
            response(ServerResponse::PeerChallenge { nonce }),
        )]);
        let error = client.authenticate(authority.clone()).unwrap_err();
        assert!(
            matches!(&error, ControlError::DeviceAccess(message) if message.contains("devx was changed")),
            "{saved}: {error:?}"
        );
        drop(client);
        served.join().unwrap();
        signer.join().unwrap();
    }
}

fn exercise_candidates_and_pages() {
    use crate::{
        artifact::Shown,
        candidates,
        terminal_ipc::{
            FrameCodec, MAX_FRAME_BYTES,
            capabilities::Capabilities,
            named::{ArtifactShow, Frame, NamedEnvelope, Operation as _},
        },
    };

    let own = Authority::session(LOCAL_TOKEN.into());
    // The capability `proved` leaves on the connection.
    let peer = Authority::session("peer-first".into());
    let list = candidates::Request::List {
        project: None,
        before: None,
        limit: 7,
    };
    let shown = Shown {
        id: uuid::Uuid::nil(),
        title: "Report".into(),
        path: "/device/report.html".into(),
        bytes: 9,
    };

    let (client, mut server) = UnixStream::pair().unwrap();
    server
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let served = thread::spawn({
        let (peer, list, shown) = (peer.clone(), list.clone(), shown.clone());
        move || {
            let connect: ClientEnvelope = read_frame(&mut server).unwrap().unwrap();
            write_frame(
                &mut server,
                &Capabilities::supported().with_frame(ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(connect.request_id),
                    proof: proof(),
                    message: ServerMessage::Response {
                        response: ServerResponse::Connected {
                            proof: proof(),
                            resumed: vec![],
                        },
                    },
                }),
            )
            .unwrap();

            let listing: ClientEnvelope = read_frame(&mut server).unwrap().unwrap();
            assert_eq!(
                listing.request,
                ClientRequest::Candidates {
                    authority: peer.clone(),
                    request: list,
                }
            );
            respond(
                &mut server,
                listing.request_id,
                ServerMessage::Response {
                    response: ServerResponse::Candidates(Box::new(candidates::Response::List(
                        candidates::ListPage {
                            candidates: vec![],
                            earlier: None,
                        },
                    ))),
                },
            );

            let Frame::Named(request) = FrameCodec::new(MAX_FRAME_BYTES)
                .read_decoding(&mut server, Frame::<ClientEnvelope>::decode)
                .unwrap()
                .unwrap()
            else {
                panic!("expected the page as a named request");
            };
            let page = request.decode_payload::<ArtifactShow>().unwrap();
            assert_eq!(page.authority, peer);
            let answer = NamedEnvelope::new(
                PROTOCOL_VERSION,
                request.request_id,
                proof(),
                ArtifactShow::CAPABILITY,
                shown,
            )
            .unwrap();
            write_frame(&mut server, &answer.wire()).unwrap();
        }
    });

    let mut client = ControlClient::from_stream(client).unwrap();
    proved(&mut client, Duration::ZERO);
    assert!(matches!(
        client.candidates(own.clone(), list).unwrap(),
        candidates::Response::List(page) if page.candidates.is_empty()
    ));
    let reply = client
        .show_artifact(ArtifactShow {
            authority: own,
            title: "Report".into(),
            source: "report.html".into(),
            page: b"<p>hi</p>".to_vec(),
        })
        .unwrap();
    assert_eq!(reply, Some(shown));
    drop(client);
    served.join().unwrap();
}

fn exercise_follow_ups() {
    use crate::{
        agent_execution::{Destination, Submit},
        commands::{NOT_ON_A_DEVICES_AGENT, Request as CommandRequest, RunRequest},
        model::{AgentId, RunId},
        terminal_ipc::capabilities::Capabilities,
    };

    let session = Authority::session(LOCAL_TOKEN.into());
    let person = Authority::default();
    let request = Submit {
        name: None,
        destination: Destination::Existing(AgentId::new()),
        prompt: "Build on it".into(),
        idempotency_key: "more".into(),
    };
    let follow_ups = [
        Operation::Submit(request.clone()),
        Operation::Prompt {
            request: request.clone(),
            interrupt: false,
        },
        Operation::ContinueInterrupted {
            request,
            interrupted: RunId::new(),
        },
    ];
    // Any answer shows that the device was asked.
    let answer = || {
        ServerMessage::Error(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "asked",
            false,
        ))
    };
    let asked = |authority: &Authority, operation: &Operation| {
        (
            ClientRequest::Agent {
                authority: authority.clone(),
                operation: operation.clone(),
            },
            answer(),
        )
    };
    let was_asked = |error: &ControlError| matches!(error, ControlError::Remote { message, .. } if message == "asked");

    for operation in &follow_ups {
        // An earlier version says nothing of such prompts. Not even a proof
        // reaches it.
        let (mut client, served) = framed_device([]);
        let error = client
            .agent(session.clone(), operation.clone())
            .unwrap_err();
        assert!(
            matches!(
                &error,
                ControlError::DeviceAccess(message)
                    if message.contains("devx runs an earlier version")
                        && message.contains("was not sent")
                        && message.contains("`cagents send`")
            ),
            "{error:?}"
        );
        assert!(client.device_peer.is_none());
        drop(client);
        served.join().unwrap();

        // The person's own prompts are theirs there too.
        let (mut client, served) = framed_device([asked(&person, operation)]);
        let error = client.agent(person.clone(), operation.clone()).unwrap_err();
        assert!(was_asked(&error), "{error:?}");
        drop(client);
        served.join().unwrap();

        // This version names the session and its computer.
        let peer = Authority::session("peer-first".into());
        let (mut client, served) = framed_device([asked(&peer, operation)]);
        client.capabilities = Capabilities::for_control_client();
        proved(&mut client, Duration::ZERO);
        let error = client
            .agent(session.clone(), operation.clone())
            .unwrap_err();
        assert!(was_asked(&error), "{error:?}");
        drop(client);
        served.join().unwrap();
    }

    // A saved command's prompt names no sender in any version, so a session
    // can start an agent with one but not give it to an agent that exists.
    let run = |authority: &Authority, agent| ClientRequest::Command {
        authority: authority.clone(),
        operation: CommandRequest::Run(RunRequest {
            command: uuid::Uuid::from_u128(1),
            revision: 1,
            subject: None,
            input: Some("Build on it".into()),
            project: None,
            agent,
            idempotency_key: uuid::Uuid::from_u128(2),
            account: None,
        }),
    };
    let existing = Some(AgentId::new());
    let peer = Authority::session("peer-first".into());
    let command = |client: &mut ControlClient, authority: &Authority, agent| {
        let ClientRequest::Command {
            authority,
            operation,
        } = run(authority, agent)
        else {
            unreachable!()
        };
        client.command(authority, operation).unwrap_err()
    };
    for capabilities in [None, Some(Capabilities::for_control_client())] {
        let (mut client, served) = framed_device([]);
        if let Some(capabilities) = capabilities {
            client.capabilities = capabilities;
        }
        let error = command(&mut client, &session, existing);
        assert!(
            matches!(&error, ControlError::DeviceAccess(message) if message == NOT_ON_A_DEVICES_AGENT),
            "{error:?}"
        );
        assert!(client.device_peer.is_none());
        drop(client);
        served.join().unwrap();
    }
    for (caller, sent, agent) in [(&person, &person, existing), (&session, &peer, None)] {
        let (mut client, served) = framed_device([(run(sent, agent), answer())]);
        proved(&mut client, Duration::ZERO);
        let error = command(&mut client, caller, agent);
        assert!(was_asked(&error), "{error:?}");
        drop(client);
        served.join().unwrap();
    }

    // Whatever else a session asks of an earlier version still goes.
    let peer = Authority::session("peer-first".into());
    let (mut client, served) = framed_device([asked(&peer, &Operation::List)]);
    proved(&mut client, Duration::ZERO);
    let error = client.agent(session, Operation::List).unwrap_err();
    assert!(was_asked(&error), "{error:?}");
    drop(client);
    served.join().unwrap();
}

fn exercise_progressing_snapshot() {
    use crate::{
        model::LaunchRecipe,
        terminal::{CellSnapshot, CellText, RowSnapshot},
    };
    use std::{io::Write as _, sync::Arc};

    const TEXT: &str = "snapshot from the device replay";
    let terminal_id = TerminalId::new();
    let (stream, mut server) = UnixStream::pair().unwrap();
    let served = thread::spawn(move || {
        accept_handshake(&mut server);
        let expect = |server: &mut UnixStream, expected| {
            let envelope: ClientEnvelope = read_frame(server).unwrap().unwrap();
            assert_eq!(envelope.request, expected);
            envelope.request_id
        };
        let reply = |server: &mut UnixStream, id, response| {
            respond(server, id, ServerMessage::Response { response });
        };
        let event = |message| ServerEnvelope {
            version: PROTOCOL_VERSION,
            proof: proof(),
            request_id: None,
            message,
        };
        let attach = expect(
            &mut server,
            ClientRequest::Attach {
                terminal_id,
                after_generation: SUPPRESS_GRID_REPLAY,
                after_event_sequence: u64::MAX,
            },
        );
        let mut terminal = TerminalDescriptor::relaunchable(
            terminal_id,
            LaunchRecipe {
                program: "/bin/sh".into(),
                arguments: Vec::new(),
                working_directory: "/".into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            None,
        );
        terminal.generation = 9;
        reply(
            &mut server,
            attach,
            ServerResponse::Attached {
                terminal: terminal.clone(),
            },
        );
        let synchronized = || {
            event(ServerMessage::Synchronized {
                terminal_id,
                generation: 9,
                event_sequence: 0,
            })
        };
        write_frame(&mut server, &synchronized()).unwrap();
        let visible = expect(
            &mut server,
            ClientRequest::SetVisibility {
                terminal_id,
                visibility: TerminalVisibility::Visible,
            },
        );
        write_frame(
            &mut server,
            &event(ServerMessage::Redraw {
                terminal_id,
                generation: 9,
            }),
        )
        .unwrap();
        reply(&mut server, visible, ServerResponse::Accepted);
        let capture = expect(
            &mut server,
            ClientRequest::Attach {
                terminal_id,
                after_generation: 0,
                after_event_sequence: u64::MAX,
            },
        );
        reply(&mut server, capture, ServerResponse::Attached { terminal });

        let columns = 120;
        let rows = 60;
        let mut cells: Vec<_> = TEXT
            .chars()
            .map(|ch| CellSnapshot {
                text: CellText::new(ch.encode_utf8(&mut [0; 4])),
                ..CellSnapshot::default()
            })
            .collect();
        cells.resize_with(usize::from(columns), CellSnapshot::default);
        let row = Arc::new(RowSnapshot {
            cells,
            ..RowSnapshot::default()
        });
        let render = crate::terminal::RenderSnapshot {
            generation: 11,
            columns,
            rows,
            lines: vec![row; usize::from(rows)].into(),
            ..crate::terminal::RenderSnapshot::empty()
        };
        let mut frame = Vec::new();
        write_frame(
            &mut frame,
            &event(ServerMessage::Snapshot {
                terminal_id,
                snapshot: TerminalSnapshot::full(&render),
            }),
        )
        .unwrap();
        for (index, chunk) in frame.chunks(frame.len().div_ceil(4)).enumerate() {
            if index > 0 {
                // The full frame takes longer than the local test budget,
                // even though bytes keep arriving on the device stream.
                thread::sleep(Duration::from_millis(450));
            }
            server.write_all(chunk).unwrap();
        }
        write_frame(&mut server, &synchronized()).unwrap();

        let ack = expect(
            &mut server,
            ClientRequest::AcknowledgeRedraw {
                terminal_id,
                generation: 11,
            },
        );
        reply(&mut server, ack, ServerResponse::Accepted);
        let detach = expect(&mut server, ClientRequest::Detach { terminal_id });
        reply(&mut server, detach, ServerResponse::Detached);
        assert!(read_frame::<ClientEnvelope>(&mut server).unwrap().is_none());
    });
    let _budget = ordinary_budget::quick();
    let mut client = ControlClient::from_stream(stream).unwrap();
    let snapshot = client.snapshot(terminal_id).unwrap();
    assert_eq!(snapshot.terminal_id, terminal_id);
    assert_eq!(snapshot.generation, 11);
    assert_eq!(snapshot.lines.first().map(String::as_str), Some(TEXT));
    assert_eq!(snapshot.lines.len(), 60);
    drop(client);
    served.join().unwrap();
}

fn framed_device<const N: usize>(
    exchanges: [(ClientRequest, ServerMessage); N],
) -> (ControlClient, thread::JoinHandle<()>) {
    let mut exchanges = exchanges.into_iter();
    device(
        move |actual| {
            let (expected, response) = exchanges.next().unwrap();
            assert_eq!(actual, expected);
            response
        },
        N,
    )
}

fn local_signer(
    listener: &std::os::unix::net::UnixListener,
    nonce: [u8; SECRET_BYTES],
    peer: uuid::Uuid,
    claim: Claim,
    proof: [u8; SECRET_BYTES],
) -> thread::JoinHandle<()> {
    let listener = listener.try_clone().unwrap();
    thread::spawn(move || {
        assert!(
            crate::descriptor::wait_for_activity(
                listener.as_fd(),
                libc::POLLIN,
                Some(Instant::now() + Duration::from_secs(5)),
            )
            .unwrap(),
            "the client never connected to the local signer"
        );
        let (stream, _) = listener.accept().unwrap();
        serve(
            stream,
            |request| {
                assert_eq!(
                    request,
                    ClientRequest::SignDeviceChallenge {
                        authority: Authority::session(LOCAL_TOKEN.into()),
                        device: "devx".into(),
                        nonce,
                    }
                );
                ServerMessage::Response {
                    response: ServerResponse::DeviceProof {
                        peer,
                        claim: claim.clone(),
                        proof,
                    },
                }
            },
            1,
        );
    })
}

#[test]
fn a_named_request_renews_the_device_capability_before_sending() {
    use crate::terminal_ipc::{
        FrameCodec, MAX_FRAME_BYTES,
        capabilities::Capabilities,
        named::{Frame, NamedEnvelope, Operation as _, WorkspaceSequence, WorkspaceSequenceReply},
    };

    let (client, mut server) = UnixStream::pair().unwrap();
    server
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let served = thread::spawn(move || {
        let connect: ClientEnvelope = read_frame(&mut server).unwrap().unwrap();
        write_frame(
            &mut server,
            &Capabilities::supported().with_frame(ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(connect.request_id),
                proof: proof(),
                message: ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: proof(),
                        resumed: vec![],
                    },
                },
            }),
        )
        .unwrap();

        let challenge: ClientEnvelope = read_frame(&mut server).unwrap().unwrap();
        assert_eq!(challenge.request, ClientRequest::PeerChallenge);
        let mut reply = challenge_then_capability("peer-renewed");
        respond(&mut server, challenge.request_id, reply(challenge.request));
        let authenticate: ClientEnvelope = read_frame(&mut server).unwrap().unwrap();
        assert!(matches!(
            authenticate.request,
            ClientRequest::PeerAuthenticate { .. }
        ));
        respond(
            &mut server,
            authenticate.request_id,
            reply(authenticate.request),
        );

        let Frame::Named(request) = FrameCodec::new(MAX_FRAME_BYTES)
            .read_decoding(&mut server, Frame::<ClientEnvelope>::decode)
            .unwrap()
            .unwrap()
        else {
            panic!("expected a named request after device renewal");
        };
        assert_eq!(request.request_id, authenticate.request_id + 1);
        assert_eq!(request.capability(), Some(WorkspaceSequence::CAPABILITY));
        request.decode_payload::<WorkspaceSequence>().unwrap();
        let answer = NamedEnvelope::new(
            PROTOCOL_VERSION,
            request.request_id,
            proof(),
            WorkspaceSequence::CAPABILITY,
            WorkspaceSequenceReply {
                identity: uuid::Uuid::nil(),
                sequence: 12,
            },
        )
        .unwrap();
        write_frame(&mut server, &answer.wire()).unwrap();
    });

    let mut client = ControlClient::from_stream(client).unwrap();
    proved(&mut client, CAPABILITY_RENEWAL);
    let reply = client
        .request_named_with(WorkspaceSequence, vouches)
        .unwrap()
        .unwrap();
    assert_eq!((reply.identity, reply.sequence), (uuid::Uuid::nil(), 12));
    assert_eq!(
        client.device_peer.as_ref().unwrap().capability,
        Authority::session("peer-renewed".into())
    );
    served.join().unwrap();
}
